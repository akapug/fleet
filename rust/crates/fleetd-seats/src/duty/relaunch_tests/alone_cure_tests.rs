//! Teeth for the 4 proven faults in `Tick::alone` (`waketick.rs`) and `seat_stop` (`duty/lifecycle.rs`).
use super::*;
use std::path::Path;
use std::sync::atomic::AtomicBool;

struct AloneFx { env: Env, global: PathBuf, boot: String, bones: fleetd_bones::Bones, panes_up: Arc<AtomicBool> }

impl AloneFx {
    // writes: fleet's own
    fn new(tag: &str, extra: Value, panes_init: bool, setup: impl FnOnce(&Path, &Path, &str, f64, &Arc<SeatsDuty>)) -> Self {
        let (boot, now) = (crate::waketick::host_boot_id().unwrap(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64());
        let mut settings = json!({"bones.seat_wake.look_s": 1, "seats.seat_wake": true, "fleet_wake.boot_settle_s": 2, "seats.live_set_every_s": 300, "seats.supervise_hosts": ["tmux"]});
        for (k, v) in extra.as_object().into_iter().flatten() { settings[k] = v.clone(); }
        let mut env = Env::new(tag, "", false, true, settings);
        fs::remove_dir_all(&env.host.old_proc).unwrap();
        let (global, state_root) = (env.root.join("_global"), env.root.join("_global/fleetd-front"));
        let _ = fs::remove_file(state_root.join("seats/me.json"));
        let (work, cfg, sid) = (env.root.join("repo"), env.root.join("cfg-home"), "3fe7bf91-1111-4222-8333-444455556660");
        let tdir = cfg.join("projects").join(work.to_string_lossy().replace(['/', '.'], "-"));
        fs::create_dir_all(&tdir).unwrap();
        fs::write(tdir.join(format!("{sid}.jsonl")), "{}\n").unwrap();
        fs::write(cfg.join(".claude.json"), json!({"projects": {work.to_string_lossy(): {"hasTrustDialogAccepted": true}}}).to_string()).unwrap();
        let mut rec = json!({"v": 2, "seat": "crash-a", "harness": "claude-native", "pane_host": "tmux", "handle": "pane-crash-a",
            "worktree": work.to_string_lossy(), "config_home": cfg.to_string_lossy(), "session": sid, "session_pid": OLD_PID, "session_pid_identity": "proc:50"}).as_object().unwrap().clone();
        crate::record::put_map(&env.duty.register(), "crash-a", &mut rec).unwrap();
        let live_dir = global.join(".state/resume-live-set");
        fs::create_dir_all(&live_dir).unwrap();
        fs::write(live_dir.join(format!("{boot}.json")), json!({"v": 1, "boot_id": boot, "seats": {"crash-a": {"session": sid, "via": "live", "last_live": crate::wake::rest::epoch_ts(now - 60.0)}}}).to_string()).unwrap();
        fs::write(global.join(".state").join(crate::wake::live_set::RECORD), json!({"v": 1, "boot_id": boot, "done_at": "2026-11-10T01:00:00Z"}).to_string()).unwrap();
        let dir = env.root.join("proc/901");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("stat"), format!("901 (claude) S 1 {} 77 0 0", ["0"; 17].join(" "))).unwrap();
        let panes_up = Arc::new(AtomicBool::new(panes_init));
        let (pf, seen) = (Arc::clone(&panes_up), env.host.seen.clone());
        env.duty.panes_fn = Some(Arc::new(move || if pf.load(Ordering::SeqCst) { Ok(Vec::new()) } else { Err("pane host down".into()) }));
        env.duty.census_fn = Some(Arc::new(move |_| {
            let mut c = Census::default();
            if seen.lock().unwrap().starts.iter().any(|s| s.seat == "crash-a") {
                c.rows.push(Row { pid: 901, ppid: LEADER, starttime: 77, comm: "claude".into(), kind: Kind::Anthropic, cli: "claude", seat: Some("crash-a".into()), home: None, session: Some(sid.into()), session_via: None, attribution: "env", family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: Some("pane-new".into()), leader: Some(LEADER), parent_pid: None, headless: false, child: false });
                c.by_seat.insert("crash-a".into(), vec![901]);
            }
            c
        }));
        let duty = Arc::new(std::mem::replace(&mut env.duty, SeatsDuty::new(&global, &state_root, None)));
        setup(&global, &state_root, &boot, now, &duty);
        let bones = fleetd_bones::Bones::start(&global).unwrap();
        crate::waketick::mount(&bones, Arc::clone(&duty)).unwrap();
        Self { env, global, boot, bones, panes_up }
    }
    fn wait_looks(&self, delta: u64) { let t = self.bones.job(crate::waketick::TICK).map_or(0, |j| j.runs) + delta; crate::testwait::until("seat-wake looks", || self.bones.job(crate::waketick::TICK).is_some_and(|j| j.runs >= t)); }
    fn started(&self) -> Vec<String> { self.env.host.seen.lock().unwrap().starts.iter().map(|s| s.seat.clone()).collect() }
    fn tries(&self) -> usize { fs::read(self.global.join(".state").join(crate::wake::live_set::RECORD)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).and_then(|v| v.as_object().and_then(|m| crate::wake::boot::attempt_count(m, &self.boot, "crash-a"))).unwrap_or(0) }
    fn live_has(&self) -> bool { fs::read(self.global.join(".state/resume-live-set").join(format!("{}.json", self.boot))).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|d| d["seats"].get("crash-a").is_some()) }
    fn proj(&self) -> Vec<String> { self.bones.cli(&["q".into(), crate::waketick::PROJECTION.into()]).lines }
}
impl Drop for AloneFx {
    fn drop(&mut self) { self.bones.stop(); let _ = fs::remove_dir_all(&self.env.root); }
}

// danger: revert: `fleet seat stop` races `Tick::alone` and restarts a seat being stopped
#[test]
fn fault_1_seat_stop_holds_start_and_alone_defers_held_seat() {
    let env = Env::new("alone-f1-stop", "", false, true, json!({}));
    let (rel, saw) = (Arc::clone(&env.duty.relaunching), Arc::new(Mutex::new(None)));
    let into = Arc::clone(&saw);
    env.host.seen.lock().unwrap().at_end = Some(Box::new(move || *into.lock().unwrap() = Some(rel.lock().unwrap().contains_key("me"))));
    let (rc, text) = env.words(&["seat", "stop", "me"]);
    assert_eq!((rc, *saw.lock().unwrap(), env.duty.relaunching.lock().unwrap().is_empty()), (0, Some(true), true), "{text}");
    // A boot pass already chose this seat. Its resume reaches the start door AFTER the stop let go.
    *env.census.lock().unwrap() = Census::default();
    let stopped = || crate::wake::rest::stop_words(&env.duty.register().get_map("me").unwrap().unwrap());
    let mark = stopped().expect("the stop was recorded");
    let late = env.duty.boot_resume_as_kernel("me");
    assert!(late.is_err() && env.host.seen.lock().unwrap().starts.is_empty(), "late restore: {late:?}");
    assert_eq!(stopped(), Some(mark));
    let (rc, text) = env.words(&["seat", "resume", "me", "--no-first-turn"]);
    assert_eq!((rc, env.host.seen.lock().unwrap().starts.len(), stopped()), (0, 1, None), "{text}");
    let held: Arc<Mutex<Option<crate::duty::relaunch::Underway>>> = Arc::default();
    let h = Arc::clone(&held);
    let fx = AloneFx::new("alone-f1-defer", json!({}), true, move |_, _, _, _, d| *h.lock().unwrap() = Some(d.hold_relaunch("crash-a", "seat stop").unwrap()));
    fx.wait_looks(8);
    assert!((fx.started().is_empty(), fx.tries()) == (true, 0), "held: {:?} {}", fx.started(), fx.tries());
    held.lock().unwrap().take();
    fx.wait_looks(8);
    assert_eq!(fx.started(), vec!["crash-a".to_owned()], "deferred must resume once released: {:?}", fx.proj());
}

// danger: reached-people: pane-host outage burns resume tries to Capped so seats stay permanently down
#[test]
fn fault_2b_alone_defers_while_pane_host_down() {
    let fx = AloneFx::new("alone-f2b", json!({}), false, |_, _, _, _, _| {});
    fx.wait_looks(8);
    assert!((fx.started().is_empty(), fx.tries()) == (true, 0), "down: {:?} {}", fx.started(), fx.tries());
    fx.panes_up.store(true, Ordering::SeqCst);
    fx.wait_looks(8);
    assert_eq!(fx.started(), vec!["crash-a".to_owned()], "{:?}", fx.proj());
}

// danger: reached-people: Tick::alone races mass_crash, active BootProgress, or boot_lock and caps seats down
#[test]
fn fault_2ac_alone_skips_crash_boot_progress_and_boot_lock() {
    let fx_c = AloneFx::new("alone-f2a1", json!({"fleet_wake.boot_settle_s": 600}), true, |_, _, _, now, d| d.raise_mass_crash(now, vec!["crash-a".into()]));
    let fx_p = AloneFx::new("alone-f2a2", json!({"fleet_wake.boot_settle_s": 600}), true, |g, _, b, _, _| {
        fs::write(g.join(".state").join(crate::wake::live_set::RECORD), json!({"v": 1, "boot_progress": {"boot": b, "pending": ["crash-a"], "checking": {}, "rows": {}}}).to_string()).unwrap();
    });
    let lk: Arc<Mutex<Option<fleetd_infra::fs::LockGuard>>> = Arc::default();
    let l = Arc::clone(&lk);
    let fx_l = AloneFx::new("alone-f2c", json!({}), true, move |g, _, _, _, _| *l.lock().unwrap() = Some(fleetd_infra::fs::LockGuard::try_exclusive(&g.join(".state").join(format!("{}.boot.lock", crate::wake::live_set::RECORD))).unwrap()));
    fx_c.wait_looks(8); fx_p.wait_looks(8); fx_l.wait_looks(8);
    assert!((fx_c.started().is_empty(), fx_c.tries(), fx_p.started().is_empty(), fx_p.tries(), fx_l.started().is_empty(), fx_l.tries()) == (true, 0, true, 0, true, 0),
        "crash={:?}/{} prog={:?}/{} lock={:?}/{}", fx_c.started(), fx_c.tries(), fx_p.started(), fx_p.tries(), fx_l.started(), fx_l.tries());
    lk.lock().unwrap().take();
    fx_l.wait_looks(8);
    assert_eq!(fx_l.started(), vec!["crash-a".to_owned()], "must resume after boot_lock released: {:?}", fx_l.proj());
}

// danger: reached-people: transient Restarting skip seals seat None forever so a failed relaunch stays down permanently
#[test]
fn fault_3_alone_restarting_skip_does_not_seal_forever() {
    let ip: Arc<Mutex<Option<PathBuf>>> = Arc::default();
    let i = Arc::clone(&ip);
    let fx = AloneFx::new("alone-f3", json!({}), true, move |_, sr, _, _, d| {
        let pid = std::process::id();
        let pdir = d.proc_dir().join(pid.to_string());
        fs::create_dir_all(&pdir).unwrap();
        fs::write(pdir.join("stat"), format!("{pid} (fleetd) S 1 {} 50 0 0", ["0"; 17].join(" "))).unwrap();
        let me = crate::wake::relaunch::current_resident(d.proc_dir());
        let path = crate::wake::relaunch::write_intent(&sr.join("seats"), "crash-a", &[], "lead", false, &me).unwrap();
        *i.lock().unwrap() = Some(path);
    });
    fx.wait_looks(8);
    assert!(fx.started().is_empty(), "must skip while Restarting: {:?}", fx.started());
    let _ = fs::remove_file(ip.lock().unwrap().take().unwrap());
    fx.wait_looks(8);
    assert_eq!(fx.started(), vec!["crash-a".to_owned()], "must resume after Restarting clears: {:?}", fx.proj());
}

// danger: lost-data: unbounded 5s spin on Action::Unknown or uncounted Action::Failed holds live_set and floods seat.woken
#[test]
fn fault_4_alone_caps_unknown_and_uncounted_failed_and_releases_live_set() {
    let fx_u = AloneFx::new("alone-f4a", json!({"seats.live_set_every_s": 2}), true, |g, _, _, _, _| fs::write(g.join(crate::wake::rebootplan::PLAN_NAME), "{corrupt").unwrap());
    let fx_f = AloneFx::new("alone-f4b", json!({"seats.live_set_every_s": 2}), true, |g, _, _, _, _| { let d = g.join(".state").join(format!("{}.lock", crate::wake::live_set::RECORD)); let _ = fs::remove_file(&d); fs::create_dir_all(&d).unwrap(); });
    for _ in 0..60 {
        if !fx_u.live_has() && !fx_f.live_has() { break; }
        assert!(fx_f.proj().iter().filter(|l| l.contains("event alone crash-a failed")).count() <= 3, "unbounded failed events: {:?}", fx_f.proj());
        fx_u.wait_looks(1);
    }
    let failed = fx_f.proj().iter().filter(|l| l.contains("event alone crash-a failed")).count();
    assert!(!fx_u.live_has() && !fx_f.live_has() && (1..=3).contains(&failed) && fx_u.started().is_empty() && fx_f.started().is_empty(),
        "u_live={} f_live={} failed={failed} proj={:?}", fx_u.live_has(), fx_f.live_has(), fx_f.proj());
}
