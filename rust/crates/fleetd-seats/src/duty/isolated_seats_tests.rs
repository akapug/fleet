
use super::*;
use crate::host::{Draft, HostError, Pane, PaneHost, Start};
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<Start>>>);
impl PaneHost for Recorder {
    fn name(&self) -> &str { "orca" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
    fn start(&self, s: &Start) -> Result<String, HostError> { let mut a = self.0.lock().unwrap(); a.push(s.clone()); Ok(format!("term_{}", a.len())) }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
    fn stop(&self, _: &str) -> Result<(), HostError> { Ok(()) }
    fn draft(&self, _: &str) -> Option<Draft> { None }
    fn send(&self, _: &str, _: &str, _: bool) -> Result<(), HostError> { Ok(()) }
}

struct NoRoster;
impl fleetd_infra::duty::Roster for NoRoster { fn known(&self, _: &str) -> Option<bool> { Some(false) } }

const DEMO_SID: &str = "11111111-2222-3333-4444-555555555555";
const OTHER_SID: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";

struct Estate { root: PathBuf, global: PathBuf, state: PathBuf, duty: SeatsDuty, host: Recorder }
impl Drop for Estate { fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); } }

impl Estate {
    fn new(tag: &str, settings: Value) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let raw = std::env::temp_dir().join(format!("fleetd-iso-{tag}-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        fs::DirBuilder::new().mode(0o700).create(&raw).unwrap();
        let root = fs::canonicalize(&raw).unwrap();
        let claude = root.join("claude");
        fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&claude, fs::Permissions::from_mode(0o700)).unwrap();
        let (global, wt) = (root.join(".fleet/_global"), root.join("dev/wt"));
        let (state, demo_home, other_home, plain) = (global.join("fleetd-front"), global.join("seats/demo-codex/claude"), global.join("seats/other-codex/claude"), global.join("cultures/plain"));
        for d in [state.join("seats"), state.join("run"), global.join(".state/seat-archive"), wt.clone(), demo_home.clone(), other_home.clone(), plain.clone(), root.join("proc")] { fs::create_dir_all(d).unwrap(); }
        fs::write(plain.join("rules.md"), "# plain\n").unwrap();
        for h in [&demo_home, &other_home] {
            fs::write(h.join("CLAUDE.md"), "# home\n").unwrap();
            fs::write(h.join(".claude.json"), json!({"projects": {wt.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        }
        let mut base = settings.as_object().cloned().unwrap_or_default();
        base.entry("fleet.culture").or_insert_with(|| json!("plain"));
        base.entry("ram.work_tmp").or_insert_with(|| json!(""));
        fs::write(global.join("settings.json"), Value::Object(base).to_string()).unwrap();
        let census = crate::census::Census::default();
        let mut duty = SeatsDuty::new(&global, &state, None).with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(|| Ok(vec![])));
        (duty.timings.start_confirm_s, duty.timings.blocking_prompt_watch_s) = (Some(0.0), Some(0.0));
        let host = Recorder::default();
        let built = host.clone();
        duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(built.clone()) as Box<dyn PaneHost>)));
        let reg = duty.register();
        for (seat, home, sid) in [("demo-codex", &demo_home, DEMO_SID), ("other-codex", &other_home, OTHER_SID)] {
            let mut rec = json!({"v": 2, "seat": seat, "harness": "claude-native", "claude_exe": claude.to_string_lossy(), "config_home": home.to_string_lossy(), "worktree": wt.to_string_lossy(), "pane_host": "orca", "session": sid});
            record::put_map(&reg, seat, rec.as_object_mut().unwrap()).unwrap();
        }
        Estate { root, global, state, duty, host }
    }
    fn starts(&self) -> usize { self.host.0.lock().unwrap().len() }
    fn call_raw(&self, words: &[&str], front_launch: bool) -> Result<Value, Refusal> {
        let req = json!({"op": WORDS_OP, "words": words});
        let caller = json!({"name": "lead", "capabilities": ["seats.manage"]});
        let call = Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller), roster: &NoRoster, deadline: Instant::now() + Duration::from_secs(60) };
        if front_launch { self.duty.launch(&call, &words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>()) } else { self.duty.call(&call) }
    }
    fn words(&self, words: &[&str]) -> (i64, String) {
        let ans = self.call_raw(words, false).unwrap();
        let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten().filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
        (ans["rc"].as_i64().unwrap_or(-1), text)
    }
}

fn check_line(verb: &str, text: &str) {
    assert!(!text.contains('\n'), "{verb}: must be one line:\n{text}");
    for needle in ["seats.isolated_seats", "0.1.12", "fleet settings revert seats.isolated_seats"] { assert!(text.contains(needle), "{verb}: missing {needle:?} in: {text}"); }
}

/// danger: login: an agent listed in stored seats.isolated_seats must never start as the owner's user across start, relaunch, resume, spawn, launch, restore-launch, or headless helper (OS-user access boundary).
#[test]
fn stored_isolated_seats_refuses_start_relaunch_resume_spawn_and_starts_nothing() {
    let e = Estate::new("core", json!({"seats.isolated_seats": ["demo-codex"]}));
    for (verb, argv) in [("start", &["seat", "start", "demo-codex", "--no-first-turn"][..]), ("relaunch-now", &["seat", "relaunch", "demo-codex", "--now", "--no-first-turn"]), ("relaunch", &["seat", "relaunch", "demo-codex", "--no-first-turn"]), ("resume", &["seat", "resume", "demo-codex", "--no-first-turn"]), ("spawn", &["seat", "spawn", "demo-codex", "--no-first-turn"])] {
        let (rc, text) = e.words(argv);
        assert_eq!((rc, e.starts()), (1, 0), "{verb}: {text}");
        check_line(verb, &text);
    }
    assert!(crate::relaunchqueue::read(&e.state.join("seats"), "demo-codex").is_none());
    for (verb, ans) in [("seat launch", e.call_raw(&["seat", "launch", "demo-codex"], false).unwrap()), ("fleet launch", e.call_raw(&["launch", "--seat", "demo-codex"], true).unwrap())] {
        assert_eq!((ans["rc"].as_i64(), ans.get("exec").is_none()), (Some(1), true), "{verb}: {ans}");
        check_line(verb, ans["notes"][0].as_str().unwrap_or(""));
    }
    let (rc, text) = e.words(&["seat", "restore-launch", "--", "--resume", DEMO_SID]);
    assert_eq!(rc, 3, "restore-launch: {text}");
    check_line("restore-launch", &text);
    check_line("helper", &launch_headless_helper(&e.duty, "demo-codex", "task/27713", None, None).unwrap_err());
    assert_eq!((e.words(&["seat", "start", "other-codex", "--no-first-turn"]).0, e.starts()), (0, 1));
    fs::write(e.global.join("settings.json"), json!({"fleet.culture": "plain", "ram.work_tmp": ""}).to_string()).unwrap();
    assert_eq!((e.words(&["seat", "start", "demo-codex", "--no-first-turn"]).0, e.starts()), (0, 2));
}

/// danger: login: delta-encoded, case-variant, wildcard, malformed, timed, or unreadable stored seats.isolated_seats must fail closed so an isolated agent never starts as the owner's user (OS-user access boundary).
#[test]
fn isolated_seats_delta_case_wildcard_malformed_and_unreadable_fail_closed() {
    for (tag, val) in [("delta", json!({"add": ["demo-codex"], "drop": []})), ("case", json!(["Demo-Codex"])), ("wildcard", json!(["*"])), ("string", json!("demo-codex")), ("mixed", json!(["other-codex", 42])), ("bad-obj", json!({"bad": ["demo-codex"]}))] {
        let e = Estate::new(tag, json!({"seats.isolated_seats": val}));
        for argv in [&["seat", "start", "demo-codex", "--no-first-turn"][..], &["seat", "relaunch", "demo-codex", "--now", "--no-first-turn"], &["seat", "resume", "demo-codex", "--no-first-turn"], &["seat", "spawn", "demo-codex", "--no-first-turn"]] {
            let (rc, text) = e.words(argv);
            assert_eq!((rc, e.starts()), (1, 0), "{tag} {argv:?}: {text}");
            check_line(tag, &text);
        }
    }
    let e = Estate::new("corrupt", json!({}));
    fs::write(e.global.join("settings.json"), "{not valid json").unwrap();
    assert!(isolated_seat_refusal(&e.duty, "demo-codex", "fleet seat start").is_err());
    for argv in [&["seat", "start", "demo-codex", "--no-first-turn"][..], &["seat", "relaunch", "demo-codex", "--now", "--no-first-turn"]] { assert!(e.call_raw(argv, false).is_err() && e.starts() == 0); }
    let live = Estate::new("timed-live", json!({"seats.isolated_seats": ["demo-codex"], "_settings_until": {"seats.isolated_seats": {"value": ["demo-codex"], "until": 4_102_444_800.0, "prior": null, "prior_present": false}}}));
    assert_eq!((live.words(&["seat", "start", "demo-codex", "--no-first-turn"]).0, live.starts()), (1, 0));
    let exp = Estate::new("timed-exp", json!({"seats.isolated_seats": ["demo-codex"], "_settings_until": {"seats.isolated_seats": {"value": ["demo-codex"], "until": 100.0, "prior": null, "prior_present": false}}}));
    assert_eq!((exp.words(&["seat", "start", "demo-codex", "--no-first-turn"]).0, exp.starts()), (0, 1));
}
