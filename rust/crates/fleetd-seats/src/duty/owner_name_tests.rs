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
        let root = std::env::temp_dir().join(format!("fleetd-owner-name-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = global.join("front");
        for dir in [state.join("seats"), root.join("proc"), root.join("tree")] { fs::create_dir_all(dir).unwrap(); }
        fs::write(global.join("settings.json"), settings).unwrap();
        let duty = SeatsDuty::new(&global, &state, None)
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
const NOT_HIS: [&str; 4] = ["seat-a", "robin-2", "not-robin", "admin"];

fn refused_as_his(said: &str, name: &str) -> bool { said.contains(&format!("{name} is a name of the owner, no agent can carry it; take another name")) }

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
