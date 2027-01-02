use super::*;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

struct QuietStub(PathBuf);
impl ChatBoundary for QuietStub {
    fn chat_dir(&self) -> &Path { &self.0 }
    fn seen(&self, seat: &str) -> PathBuf { self.0.join(format!("{seat}.seen")) }
    fn pass(&self, ask: &BoundaryAsk<'_>) -> BoundaryPass {
        BoundaryPass { outcome: BoundaryOutcome::Quiet, seen: self.seen(ask.seat), moves: Vec::new(), quiet_until: None }
    }
    fn spend(&self, _: &[Value]) -> Result<(), String> { Ok(()) }
}

#[test]
fn a_helpers_hand_in_carries_its_id() {
    let call = |command: &str| {
        let payload = json!({"agent_id": "h1", "tool_name": "Bash", "tool_input": {"command": command}});
        helper_call(payload.as_object().unwrap(), true)
    };
    assert_eq!(call("cd /l && timeout 590 fleet land enter 2>&1 | tail -3").as_deref(), Some("export FLEET_CHAT_HELPER=h1; "));
    assert_eq!((call("fleet land heads fleet"), call("echo 'fleet land enter'")), (None, None));
}

#[test]
fn a_helper_reaches_its_agent_from_inside_a_script_file() {
    let call = |agent: Option<&str>, command: &str| {
        let mut payload = json!({"tool_name": "Bash", "tool_input": {"command": command}});
        if let Some(agent) = agent {
            payload.as_object_mut().unwrap().insert("agent_id".into(), json!(agent));
        }
        helper_call(payload.as_object().unwrap(), true)
    };
    let marked = "export FLEET_CHAT_HELPER=h1; ";
    // A script file the shell runs: the mark goes on the shell call.
    assert_eq!(call(Some("h1"), "bash /tmp/q.sh").as_deref(), Some(marked));
    assert_eq!(call(Some("h1"), "cd /l && bash q.sh | tail -1").as_deref(), Some(marked));
    assert_eq!(call(Some("h1"), "bash -c 'fleet chat dm alice hi'").as_deref(), Some(marked));
    assert_eq!(call(Some("h1"), "sh /tmp/q.sh").as_deref(), Some(marked));
    // The seat's own main session (no `agent_id`) never gets the mark.
    assert_eq!(call(None, "bash /tmp/q.sh"), None);
    // A read/ack/search/wait typed straight is not marked, as now.
    assert_eq!(call(Some("h1"), "fleet chat read --room ops"), None);
    assert_eq!(call(Some("h1"), "git grep bash"), None);
    assert_eq!(call(Some("h1"), "cat /tmp/q.sh"), None);
    // A payload without a valid `agent_id` carries no mark.
    assert_eq!(call(None, "bash /tmp/q.sh"), None);
    let act = |command: &str| call(Some("h1"), command);
    assert_eq!(act("fleet settings set hooks.x true").as_deref(), Some(marked));
    assert_eq!(act("fleet push fix-branch").as_deref(), Some(marked));
    assert_eq!(act("fleet seat stop kim").as_deref(), Some(marked));
    assert_eq!(act("fab work release lane-x").as_deref(), Some(marked));
    assert_eq!(act("fleet land heads fleet"), None, "a read of the list stays bare");
    assert_eq!(act("fleet settings get hooks.x"), None);
    assert_eq!(act("fleet chat post ops 'hi'").as_deref(), Some(marked));
    assert_eq!(act("fleet chat read --room ops"), None);
    assert_eq!(act("fleet chat wait --seat bob --bundle 600"), None);
    assert_eq!(act("git status"), None);
}

#[test]
fn non_chat_read_post_tool_use_skips_registry_room_lookup() {
    let dir = std::env::temp_dir().join(format!(
        "g5-chatdeliv-noroom-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&dir);
    let chat_dir = dir.join("chat");
    let repo_dir = dir.join("repo");
    std::fs::create_dir_all(&chat_dir).unwrap();
    std::fs::create_dir_all(repo_dir.join(".git")).unwrap();
    let mut projects = Map::new();
    for i in 0..80usize {
        projects.insert(
            format!("proj-{i:03}"),
            json!({"path": format!("/tmp/proj-{i:03}"), "pad": "r".repeat(1200)}),
        );
    }
    std::fs::write(dir.join("registry.json"), serde_json::to_vec(&json!({"projects": projects})).unwrap()).unwrap();

    let seam = ChatSeam(Arc::new(QuietStub(chat_dir)));
    let repo_str = repo_dir.to_string_lossy().into_owned();
    let mut payload = Map::new();
    payload.insert("tool_name".into(), json!("Read"));
    payload.insert("session_id".into(), json!("sess-1"));
    let boundary = Boundary {
        seat: Some("seat-a"),
        harness: Some("sess-1"),
        session: Some("sess-1"),
        cwd: Some(&repo_str),
        sidechain: false,
        key_file: None,
        rest: Ok(None),
        held: false,
        global_dir: &dir,
        now: 1000.0,
        payload: Some(&payload),
        tool_use_id: None,
        helper_agent: None,
        helper_to: None,
        tasks: None,
            owner_opened: false,
    };

    let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
    for _ in 0..10 {
        let mut ans = RuleAnswer {
            id: RULE.into(),
            verdict: RuleVerdict::CannotDecide {
                why: "not_moved:chat-delivery.owed".into(),
                fault: Fault::Rule,
            },
            effects: Vec::new(),
        };
        answer(&seam, &boundary, &mut ans);
        assert_eq!(ans.verdict, RuleVerdict::Abstain);
    }
    let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
    assert!(
        delta < 4096,
        "10 non-chat-read PostToolUse calls read {delta}B (expected < 4 KiB; eager room_of before tool_result)"
    );
    let _ = std::fs::remove_dir_all(&dir);
}
