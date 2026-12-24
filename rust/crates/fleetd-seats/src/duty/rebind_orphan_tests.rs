//! One seat's own orphaned terminal put back by its rebind (`lifecycle::reattach_own`): only the pane that runs the session on
//! the seat's record, only for a named seat with --apply, never a parked pane, nothing on a pane list that does not read.
use super::*;
use crate::host::{HostError, Pane, PaneHost, Start};
use std::sync::{Arc, Mutex};

const OWN: &str = "11111111-2222-3333-4444-555555555555";
const OTHER: &str = "66666666-7777-8888-9999-000000000000";

#[derive(Clone)]
struct Host { panes: Result<Vec<Pane>, ()>, moved: Arc<Mutex<Vec<String>>> }
impl PaneHost for Host {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { self.panes.clone().map_err(|()| HostError::unreadable("no list")) }
    fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no start") }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { panic!("no tail") }
    fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
    fn send(&self, _: &str, _: &str, _: bool) -> Result<(), HostError> { panic!("no send") }
    fn reattach(&self, handle: &str) -> Result<(), HostError> { self.moved.lock().unwrap().push(handle.into()); Ok(()) }
}

fn orphan(handle: &str, leader: i64) -> Pane { Pane { handle: handle.into(), alive: true, orphaned: true, leader: Some(leader), ..Pane::default() } }

/// The rebind's answer and the handles its host was told to put back; `mine` and `theirs` are two live seats' processes.
fn rebind(tag: &str, panes: Result<Vec<Pane>, ()>, words: &[&str]) -> (CliAnswer, Vec<String>) {
    let root = std::env::temp_dir().join(format!("fleetd-rebind-orphan-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let global = root.join("_global");
    let state = global.join("front");
    std::fs::create_dir_all(state.join("seats")).unwrap();
    let mut census = crate::census::Census::default();
    for (seat, session, pid) in [("mine", OWN, 4242), ("theirs", OTHER, 5252)] {
        census.rows.push(crate::census::Row {
            pid, ppid: 1, starttime: 777, comm: "claude".into(), kind: crate::census::Kind::Anthropic, cli: "claude",
            seat: Some(seat.into()), home: None, session: Some(session.into()), session_via: Some("harness"), attribution: "env",
            family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: None, leader: Some(pid),
            parent_pid: None, headless: false, child: false,
        });
        census.by_seat.insert(seat.into(), vec![pid]);
    }
    let mut duty = SeatsDuty::new(&global, &state, None).with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(|| Ok(vec![])));
    let host = Host { panes, moved: Arc::default() };
    let moved = Arc::clone(&host.moved);
    duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(host.clone()) as Box<dyn PaneHost>)));
    for (seat, session) in [("mine", OWN), ("theirs", OTHER)] {
        let mut rec = json!({"seat": seat, "harness": "claude-native", "session": session, "pane_host": "orca", "handle": "term_gone"});
        record::put_map(&duty.register(), seat, rec.as_object_mut().unwrap()).unwrap();
    }
    let ans = super::lifecycle::seat_rebind(&duty, &words.iter().map(|w| w.to_string()).collect::<Vec<_>>());
    let _ = std::fs::remove_dir_all(&root);
    let moved = moved.lock().unwrap().clone();
    (ans, moved)
}

#[test]
fn a_named_seats_rebind_puts_back_its_own_orphan_and_no_other() {
    let both = || Ok(vec![orphan("term_theirs", 5252), orphan("term_mine", 4242), orphan("term_nobody", 9)]);
    assert_eq!(rebind("own", both(), &["mine", "--apply"]).1, ["term_mine"]);
    assert!(rebind("plan", both(), &["mine"]).1.is_empty(), "a plan moves nothing");
    assert!(rebind("all", both(), &["--all", "--apply"]).1.is_empty(), "--all moves nothing");
    let parked = Pane { parked: true, ..orphan("term_mine", 4242) };
    assert!(rebind("parked", Ok(vec![parked]), &["mine", "--apply"]).1.is_empty(), "a parked pane is the seat's live pane");
}

#[test]
fn an_unreadable_pane_list_or_two_matching_orphans_refuse_the_rebind() {
    for (tag, panes, says) in [("unread", Err(()), "did not read"), ("two", Ok(vec![orphan("a", 4242), orphan("b", 4242)]), "2 orphaned panes")] {
        let (ans, moved) = rebind(tag, panes, &["mine", "--apply"]);
        assert!(ans.rc == 1 && format!("{:?}{:?}", ans.lines, ans.notes).contains(says), "{tag}: {:?} {:?}", ans.lines, ans.notes);
        assert!(moved.is_empty(), "{tag}: {moved:?}");
    }
}
