//! END TO END over duty 2's wall pass (`SeatsDuty::wall_turns`): a Devin pane at its wall PARKS the seat on the
//! reset (`wall_park` phase parked, `reset_at` the reset), an ordinary typed wake is held meanwhile (the beacons'
//! reach and chat's typed wake see a walled seat, not an idle one), and at the reset the wall-wake types its
//! continue line ONCE.

use super::*;
use crate::host::{Draft, DraftState, HostError, Pane, PaneHost, Start};
use crate::walldoor::{Door, Waker};
use crate::wake::rebind::PaneInfo;
use std::cell::RefCell;
use std::fs;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

const SEAT: &str = "devin-fixture";
const SWE21: &str = include_str!("../../tests/fixtures/devin-wall-swe21.txt");
const DSFLASH: &str = include_str!("../../tests/fixtures/devin-wall-dsflash.txt");
const NARROW_DEVIN_1217: &str = "\
 ▲ Something went wrong
   Reached free model rate limit. Upgrade to Max for higher limits, or switch to a
   different model. Your limit will reset in 40 minutes (at 12:01 UTC). Send a message to
   retry
 ● ~/dev/seat
─────────────────────────────────────────────── Rearm fleet seat, check messages, hand … ─
❭ Ask Devin to build features, fix bugs, or work on your code
──────────────────────────────────────────────────────────────────────────────────────────
SWE-2 Flash Medium · bypass · 48 subagents ↓                        ctrl+o to expand edits
";
const T0: f64 = 1_797_197_040.0;

/// The swe21 pane redrawn NOW: the park's guard and every typer's gate read the seat's line on the real clock (as they
/// must live), so the card's 22:01 UTC clock is moved to the minute 37 minutes ahead of this run. -> (pane, now, reset).
fn swe21_now() -> (String, f64, f64) {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let reset = ((now + 37.0 * 60.0) / 60.0).floor() * 60.0;
    let clock = crate::health::clock_hm(reset).trim_end_matches('Z').to_owned();
    (SWE21.replace("22:01 UTC", &format!("{clock} UTC")), now, reset)
}
const DAILY_0800: f64 = 1_797_235_200.0;

struct TypingHost { sends: RefCell<Vec<String>> }
impl PaneHost for TypingHost {
    fn name(&self) -> &str { "headless" }
    fn present(&self) -> bool { true }
    fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> { Ok(vec![]) }
    fn start(&self, _: &Start) -> Result<String, HostError> { panic!("a live walled seat is typed its turn, never relaunched") }
    fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok(String::new()) }
    fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop") }
    fn draft(&self, _: &str) -> Option<Draft> { Some(Ok((String::new(), DraftState::String))) }
    fn send(&self, _: &str, text: &str, _: bool) -> Result<(), HostError> {
        self.sends.borrow_mut().push(text.to_owned());
        Ok(())
    }
}

/// This test process's pid and kernel start time (`/proc/self/stat` field 22).
fn me() -> (i64, u64) {
    let stat = fs::read_to_string("/proc/self/stat").unwrap();
    let after = &stat[stat.rfind(')').unwrap() + 2..];
    (i64::from(std::process::id()), after.split_whitespace().nth(19).unwrap().parse().unwrap())
}

struct World { root: PathBuf, duty: SeatsDuty }
impl World {
    /// A live Devin seat on a headless pane whose screen is `pane`, its data home the shared devin-shared credential's,
    /// and `money` (when given) the money readers' snapshot.
    fn new(pane: &str, money: Option<Value>) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let root = std::env::temp_dir().join(format!("fleetd-devin-wall-{}-{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
        let _ = fs::remove_dir_all(&root);
        let global = root.join("_global");
        let state = global.join("front");
        let chat = global.join("chat");
        // The pane's process is this test's own: the headless host proves a pane alive against the real /proc.
        let (pid, start) = me();
        for dir in [state.join("panes"), chat.clone(), global.join("seats/devin-shared/devin-cli"), global.join(".state"), root.join(format!("proc/{pid}")), root.join("tree")] {
            fs::create_dir_all(dir).unwrap();
        }
        fs::write(global.join("settings.json"), json!({
            "bones.seathealth.wall_door": true, "seats.integrator_seat": "operator", "seats.pane_host": "headless",
            // No limit word of its own: a live estate sets none, so the pane is read by the shipped one.
            "seats.pane_tail_lines": 40, "seats.wall_regex": "",
            "seats.wall_regex_by_harness": [], "seats.hook_recent_s": 300, "seats.pane_list_max_age_s": 0,
        }).to_string()).unwrap();
        if let Some(money) = money { fs::write(global.join(".state/money-readers.json"), money.to_string()).unwrap(); }
        let log = state.join("panes/pane_1.log");
        fs::write(&log, pane).unwrap();
        fs::write(state.join("panes/pane_1.json"), json!({"handle": "pane_1", "pid": pid, "start": start, "log": log}).to_string()).unwrap();
        fs::write(root.join(format!("proc/{pid}/stat")), format!("{pid} (devin) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 {start} 0 0")).unwrap();
        let mut census = crate::census::Census::default();
        census.by_seat.insert(SEAT.into(), vec![pid as _]);
        census.rows.push(crate::census::Row {
            pid: pid as _, ppid: 1, starttime: start as _, comm: "devin".into(), kind: crate::census::Kind::Vendor, cli: "vendor",
            seat: Some(SEAT.into()), home: None, session: None, session_via: None, attribution: "env",
            family_env: None, session_shared: false, harness_pid: None, cwd: None, pane: Some("pane_1".into()), leader: None,
            parent_pid: None, headless: false, child: false,
        });
        let pane_row = PaneInfo { handle: "pane_1".into(), alive: true, leader: Some(100), title: None };
        let duty = SeatsDuty::new(&global, &state, Some(chat))
            .with_runtime(root.join("proc"), Arc::new(move |_| census.clone()), Arc::new(move || Ok(vec![pane_row.clone()])));
        let home = global.join("seats/devin-shared/devin-cli");
        let mut record = json!({"seat": SEAT, "harness": "vendor-cli", "cli": "devin", "family": "devin",
            "agent_cmd": format!("env XDG_DATA_HOME={} devin --model swe-2-1-medium --permission-mode dangerous", home.display()),
            "worktree": root.join("tree"), "pane_host": "headless", "handle": "pane_1"});
        record::put_map(&duty.register(), SEAT, record.as_object_mut().unwrap()).unwrap();
        duty.bind_pane_door(crate::walldoor::Door::new(&global), global.join(".state/landfast")).unwrap();
        World { root, duty }
    }
    /// The seat's facts as the park's guard reads them, for a failure message.
    fn facts(&self) -> String { format!("{:?}", self.duty.verdict_with(SEAT, &self.duty.walk_census(), &self.duty.proc_root)) }
    fn entry(&self) -> Value { Door::new(&self.duty.global_dir).held().unwrap_or_default().get(SEAT).cloned().unwrap_or(Value::Null) }
    fn pass(&self, now: f64) -> Vec<String> {
        let free = || Some(false);
        self.duty.wall_turns(now, None, Some(&free))
    }
    /// One `walldoor` tick with `host` as its pane waker.
    fn wake(&self, host: &TypingHost, now: f64) -> Vec<String> {
        self.duty.tick_door_with_host(&self.duty.register(), "headless", host, now)
    }
    /// The typed-line wall gate at `now`.
    fn gate(&self, now: f64) -> Option<(String, String)> {
        let register = self.duty.register();
        let holds = DutyHolds { duty: &self.duty, register: &register, now: Some(now), asking: None };
        holds.pane_wall_hold(SEAT, &register.get_map(SEAT).unwrap().unwrap(), now)
    }
    fn ordinary(&self, host: &TypingHost, now: f64) -> String {
        let register = self.duty.register();
        let settings = DutyRecipeSettings { global: &self.duty.global_dir };
        let waker = DutyWaker { duty: &self.duty, register: &register, host_name: "headless", host, settings: &settings, now, asking: None };
        waker.resume(SEAT, "[from beacons] [reach] a row", "ordinary").unwrap().map(|(s, _)| s).unwrap_or_default()
    }
}
impl Drop for World {
    fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
}

/// danger: lost-data: a helper the wall cut and the wake does not name is left with its work half done.
#[test]
fn a_devin_walls_wake_names_the_helpers_the_wall_cut() {
    // A store in the CLI's shape: `a1` reads as running, `a2` ended on this wall's limit, `a3` reported, `a0` on an earlier
    // wall's.
    let helper_store = |world: &World, wall: f64| {
        let dir = world.duty.global_dir.join("seats/devin-shared/devin-cli/devin/cli");
        fs::create_dir_all(&dir).unwrap();
        let con = rusqlite::Connection::open(dir.join("sessions.db")).unwrap();
        con.execute_batch(
            "create table subagent_heads (session_id text, agent_id text, chain_node_id integer, updated_at real);
             create table message_nodes (session_id text, node_id integer, parent_node_id integer, chat_message text, created_at real);
             create table tool_call_state (session_id text, tool_call_id text, tool_call_json text);",
        ).unwrap();
        let node = |id: i64, at: f64, role: &str, content: String, call: &str| {
            let msg = json!({"role": role, "content": content, "tool_call_id": call}).to_string();
            con.execute("insert into message_nodes values ('s1', ?, null, ?, ?)", rusqlite::params![id, msg, at]).unwrap();
        };
        let limit = "[Error] Reached free model rate limit. Upgrade to Max for higher limits.";
        let end = |agent: &str, report: &str| format!("<subagent_completion_notification>\n[Background subagent with agent_id={agent} completed]\n\n{report}\n</subagent_completion_notification>");
        for (i, agent) in ["a0", "a1", "a2", "a3"].into_iter().enumerate() {
            let i = i as i64;
            node(1 + i, wall - 4000.0, "tool", format!("Background subagent started with agent_id={agent}."), agent);
            con.execute("insert into tool_call_state values ('s1', ?, ?)", rusqlite::params![agent, json!({"rawInput": {"title": format!("piece {agent}"), "task": "read"}}).to_string()]).unwrap();
            con.execute("insert into subagent_heads values ('s1', ?, ?, ?)", rusqlite::params![agent, 10 + i, wall]).unwrap();
            node(10 + i, wall - 3000.0, "tool", "a call's answer".into(), "c");
        }
        node(20, wall - 3000.0, "system", end("a0", limit), "");
        node(21, wall + 30.0, "system", end("a2", limit), "");
        node(22, wall + 40.0, "system", end("a3", "the report names a rate limit"), "");
    };
    let typed = |store: &str| {
        let (pane, now, reset) = swe21_now();
        let world = World::new(&pane, None);
        let register = world.duty.register();
        let mut record = register.get_map(SEAT).unwrap().unwrap();
        record.insert("session".into(), json!("s1"));
        record::put_map(&register, SEAT, &mut record).unwrap();
        world.pass(now);
        match store {
            "cut" => helper_store(&world, world.entry()["since"].as_f64().unwrap()),
            "unread" => {
                let dir = world.duty.global_dir.join("seats/devin-shared/devin-cli/devin/cli");
                fs::create_dir_all(&dir).unwrap();
                fs::write(dir.join("sessions.db"), "not a database").unwrap();
            }
            _ => {}
        }
        let host = TypingHost { sends: RefCell::new(Vec::new()) };
        let said = world.wake(&host, reset + 120.0);
        let sends = host.sends.borrow().clone();
        assert_eq!(sends.len(), 1, "{store}: {said:?} {sends:?}");
        sends[0].clone()
    };
    let (none, unread, cut) = (typed("none"), typed("unread"), typed("cut"));
    assert_eq!(none.len(), unread.len(), "{unread}");
    assert!(!none.contains("RESUME") && !unread.contains("RESUME"), "{none} / {unread}");
    let part = &cut[cut.find(" The wall cut ").unwrap_or_else(|| panic!("{cut}"))..];
    assert!(part.starts_with(" The wall cut 2 helper(s)") && part.ends_with("RESUME: a1 \"piece a1\"; a2 \"piece a2\";"), "{part}");
    assert!(cut.len() - part.len() == none.len() && part.len() <= 601, "{cut}");
}

fn money(families: &[&str], reset: f64) -> Value {
    json!({"v": 1, "ts": "2026-12-13T21:13:45Z", "readings": [{"reader": "devin-user-status", "account": "81f91c4d", "status": "ok",
        "families": families, "windows": [{"label": "1d", "reset_at": reset, "seconds": 86400, "source": "measured", "used_percent": 100.0},
        {"label": "7d", "reset_at": 1_797_753_600.0, "seconds": 604_800, "source": "measured", "used_percent": 50.0}]}]})
}

#[test]
fn a_devin_rate_limit_wall_parks_until_its_utc_clock_and_wakes_once() {
    let (pane, now, reset) = swe21_now();
    let world = World::new(&pane, None);
    // Before any wall pass states its reset, the read wall alone holds every typer (the beacons' reach line among them).
    let early = TypingHost { sends: RefCell::new(Vec::new()) };
    assert_eq!(world.ordinary(&early, now), "held-seat", "a pane at its wall takes no typed line before its reset");
    assert!(early.sends.borrow().is_empty());
    let gate = world.gate(now).expect("the read wall holds, with nothing told");
    assert!(gate.1.starts_with("pane-wall:"), "{gate:?}");
    let lines = world.pass(now);
    let at = crate::health::clock_hm(reset);
    assert!(lines.iter().any(|l| l.contains(&format!("wall door watched until {at}"))), "{lines:?}");
    let entry = world.entry();
    assert!(entry["resumed"].is_null() && entry["released"].is_null(), "{lines:?} {entry} {}", world.facts());
    assert_eq!(entry["until"], json!(reset), "{entry}");
    assert_eq!(entry["hold"], json!("watch"), "a Devin seat is watched, never stopped onto a fresh conversation: {entry}");
    assert_eq!(entry["watch_only"], json!(true), "{entry}");
    assert!(world.duty.register().get_map(SEAT).unwrap().unwrap().get("wall_park").is_none(), "no legacy wall_park written");
    let host = TypingHost { sends: RefCell::new(Vec::new()) };
    assert!(world.gate(reset - 5.0).is_some(), "the read wall still holds just before its reset");
    assert!(world.wake(&host, reset - 5.0).is_empty(), "nothing wakes before the reset");
    assert!(host.sends.borrow().is_empty(), "no line before the reset");
    let woke = world.wake(&host, reset + 40.0);
    assert!(woke.iter().any(|l| l.contains("typed its first line") || l.contains("resumed")), "{woke:?}");
    let sends = host.sends.borrow().clone();
    assert_eq!(sends.len(), 1, "exactly one line after the reset: {sends:?}");
    assert!(world.entry()["resumed"].is_number(), "resumed entry: {}", world.entry());
    assert!(world.wake(&host, reset + 400.0).is_empty(), "a resumed door entry types nothing again");
    assert_eq!(host.sends.borrow().len(), 1);
    assert_eq!(world.gate(reset + 60.0), None, "past its reset the read wall holds nothing, the card still drawn");
}

/// A Devin record names its session once its lock proves one (crate::devinstore::locked_session). Its wall wake still reads
/// the turn off its screen: a hook record gone quiet behind a wall says nothing, and the continue turn would never be typed.
#[test]
fn a_devin_seat_whose_record_names_its_session_is_still_woken_off_its_screen() {
    let (pane, now, reset) = swe21_now();
    let world = World::new(&pane, None);
    world.duty.register().update_map(SEAT, |r| { r.insert("session".into(), json!("mossy-lantern")); true }).unwrap();
    let lines = world.pass(now);
    assert!(world.entry()["resumed"].is_null() && world.entry()["until"] == json!(reset), "{lines:?} {}", world.facts());
    let host = TypingHost { sends: RefCell::new(Vec::new()) };
    let woke = world.wake(&host, reset + 40.0);
    assert!(woke.iter().any(|l| l.contains("typed its first line") || l.contains("resumed")), "{woke:?}");
    assert_eq!(host.sends.borrow().len(), 1, "exactly one line after the reset");
}

/// Meta's ruling on neon's HOLD point 1: a Claude seat showing its own limit dialog is never held by the read wall.
#[test]
fn a_claude_seat_at_its_limit_dialog_is_never_held_by_the_read_wall() {
    let world = World::new("You've hit your 5-hour limit · resets 1:10am (America/Los_Angeles)\n", None);
    let mut settings: Map<String, Value> = serde_json::from_slice(&fs::read(world.duty.global_dir.join("settings.json")).unwrap()).unwrap();
    settings.insert("seats.wall_regex_by_harness".into(), json!(["claude-proxy=(?i)you(?:'|\u{2019})?ve hit your [\\w-]+ limit\\b"]));
    fs::write(world.duty.global_dir.join("settings.json"), Value::Object(settings).to_string()).unwrap();
    let register = world.duty.register();
    let mut record = register.get_map(SEAT).unwrap().unwrap();
    record.insert("harness".into(), json!("claude-proxy"));
    for key in ["cli", "family", "agent_cmd"] { record.remove(key); }
    record::put_map(&register, SEAT, &mut record).unwrap();
    // Control: this seat's own wall pattern reads the dialog as a wall, so the gate's silence below is its scope, not a miss.
    let dialog = "You've hit your 5-hour limit · resets 1:10am (America/Los_Angeles)\n";
    let line = crate::health::pane_line_state(&record, &DutyRecipeSettings { global: &world.duty.global_dir }, dialog, T0);
    assert_eq!(line.0, crate::state::LINE_REFUSING, "{line:?}");
    let holds = DutyHolds { duty: &world.duty, register: &register, now: Some(T0), asking: None };
    assert_eq!(holds.pane_wall_hold(SEAT, &record, T0), None);
    match crate::host::Holds::hold_episode(&holds, SEAT) {
        Ok((None, None)) => {}
        other => panic!("the autoswitch's dismissal must stay typeable: {other:?}"),
    }
}

/// AN OVERRIDE OF ONE CLI'S WORD KEEPS EVERY OTHER'S: the settings file held the opencode word of
/// `seats.vendor_cli_limit_regex` alone, `fleet settings get` merged it over the shipped list by word, and duty 2's
/// own read took it as the whole list. No agy, grok or devin wall was seen: the account switch said "no quota
/// banner" over a pane full of them, and the typing gate held nothing, while `fleet seat state` (the front's fold)
/// read the seat Cut off.
#[test]
fn an_override_of_one_clis_wall_word_keeps_every_other_clis() {
    let world = World::new(DSFLASH, None);
    let global = &world.duty.global_dir;
    fs::write(global.join("settings.json"), json!({"seats.vendor_cli_limit_regex": ["opencode=out of free words"], "seats.vendor_cli_login_check": ["grok="]}).to_string()).unwrap();
    let words = |key: &str| crate::recipe::word_list(&DutyRecipeSettings { global }, key).unwrap();
    let limits = words("seats.vendor_cli_limit_regex");
    assert!(limits.contains(&"opencode=out of free words".to_owned()), "the host's own word stands: {limits:?}");
    assert_eq!(limits.iter().filter(|w| w.starts_with("opencode=")).count(), 1, "{limits:?}");
    for cli in ["agy=", "grok=", "devin="] {
        assert!(limits.iter().any(|w| w.starts_with(cli)), "{cli} keeps its shipped wall word: {limits:?}");
    }
    // A word set empty is taken off the list, as `fleet settings get` reads it; the others stand.
    let logins = words("seats.vendor_cli_login_check");
    assert!(!logins.iter().any(|w| w.starts_with("grok=")) && logins.iter().any(|w| w.starts_with("agy=")), "{logins:?}");
    // The same answer through the duty's other readers, and the file as written for the one that rewrites it.
    assert_eq!(read_settings_map(global).unwrap()["seats.vendor_cli_limit_regex"].as_array().unwrap().len(), limits.len());
    assert_eq!(read_settings_file(global).unwrap()["seats.vendor_cli_limit_regex"], json!(["opencode=out of free words"]));
    let seen = crate::health::pane_line_state(json!({"harness": "vendor-cli", "family": "gemini-agy", "agent_cmd": "agy --model gemini-x"}).as_object().unwrap(),
        &DutyRecipeSettings { global }, "⚠ Individual quota reached. Resets in 70h17m5s.\n", T0);
    assert_eq!(seen.0, crate::state::LINE_REFUSING, "{seen:?}");
}

fn fresh_daily() -> Value {
    let mut snapshot = money(&["devin-shared"], DAILY_0800);
    snapshot["readings"][0]["measured_at"] = json!(T0 - 30.0);
    snapshot["readings"][0]["seats"] = json!(["devin-shared"]);
    snapshot
}

fn configure(world: &World, key: &str, value: Value) {
    let path = world.duty.global_dir.join("settings.json");
    let mut settings: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    settings[key] = value;
    fs::write(path, settings.to_string()).unwrap();
}

#[test]
fn timeless_devin_page_rests_on_its_spent_meter_and_only_the_door_wakes_it() {
    use crate::{wake::{read, Reader}, walldoor::{self, Door, Seams}};
    let world = World::new(DSFLASH, Some(fresh_daily()));
    configure(&world, "bones.seathealth.dated_wait_grace_s", json!(37));
    let global = &world.duty.global_dir;
    let until = DAILY_0800 + 37.0;
    let lines = world.pass(T0);
    let Reader::Read(rest) = read::rest_record(global, SEAT) else { panic!("missing REST: {lines:?}") };
    assert_eq!((rest.by.as_str(), rest.until), (walldoor::BY, Some(until)));
    assert!(rest.because.contains("meter") && !rest.because.contains("stated wait"), "{}", rest.because);
    world.pass(T0 + 5.0);
    // Simulate a front restart once the money reader is stale: the door still owns this wake.
    world.duty.walls.lock().unwrap().notified.clear();
    world.pass(T0 + 4000.0);
    assert!(!Door::new(global).owed().unwrap().contains_key(SEAT));
    let door = Door::new(global);
    let entry = door.held().unwrap()[SEAT].clone();
    assert_eq!(entry["rest_at"], json!(T0));
    assert_eq!(entry["resume_at"], json!(until));
    assert_eq!(entry["stopped"], false);
    let host = TypingHost { sends: RefCell::default() };
    let register = world.duty.register();
    let settings = DutyRecipeSettings { global };
    let waker = DutyWaker { duty: &world.duty, register: &register, host_name: "headless", host: &host, settings: &settings, now: until, asking: None };
    let seams = Seams { lanes: &|_| (vec![], None), tickets: &|_| (Some(vec![]), None), stop: None, resume: None,
        waker: Some(&waker), quiet: None, tell: &|_, _, _| {}, hands: None };
    let tick = |now| world.duty.wall_door_turn(&door, &seams, &|_| None,
        &|_, _, _| panic!("a pane-only wall must not borrow the host meter"), now);
    assert!(tick(until - 1.0).is_empty());
    assert!(host.sends.borrow().is_empty());
    let woke = tick(until);
    assert!(tick(until + 5.0).is_empty());
    let sends = host.sends.borrow();
    assert_eq!(sends.len(), 1, "{woke:?}");
    assert!(woke.iter().any(|l| l.contains("wall door typed its first line")), "{woke:?}");
    assert!(sends[0].contains("your pool's meter"), "{sends:?}");
}

#[test]
fn timeless_devin_rest_requires_one_fresh_owned_measured_spent_window() {
    for (key, value) in [("/measured_at", json!(T0 - 121.0)), ("/measured_at", json!(T0 + 1.0)),
        ("/measured_at", Value::Null), ("/seats", json!(["another"])), ("/families", json!(["another"])),
        ("/windows/0/source", json!("estimated")), ("/windows/0/used_percent", json!(99)),
        ("/windows/0/reset_at", json!(T0)), ("no_seats", Value::Null), ("two_windows", Value::Null), ("duplicate", Value::Null)] {
        let mut snapshot = fresh_daily();
        if key == "no_seats" {
            snapshot["readings"][0].as_object_mut().unwrap().remove("seats");
        } else if key == "two_windows" {
            let windows = snapshot["readings"][0]["windows"].as_array_mut().unwrap();
            windows.push(windows[0].clone());
        } else if key == "duplicate" {
            let mut other = snapshot["readings"][0].clone();
            other["account"] = json!("another");
            snapshot["readings"].as_array_mut().unwrap().push(other);
        } else {
            *snapshot["readings"][0].pointer_mut(key).unwrap() = value;
        }
        let world = World::new(DSFLASH, Some(snapshot));
        configure(&world, "moneyread.interval_s", json!(60));
        let lines = world.pass(T0);
        assert_eq!(world.entry(), Value::Null, "{key}: {lines:?}");
        assert!(!crate::walldoor::Door::new(&world.duty.global_dir).owed().unwrap().contains_key(SEAT), "{key}");
        assert!(matches!(crate::wake::read::rest_record(&world.duty.global_dir, SEAT), crate::wake::Reader::Absent), "{key}: {lines:?}");
    }
}

#[test]
fn timeless_devin_retries_the_same_page_after_the_meter_or_door_recovers() {
    use crate::{wake::{read, Reader}, walldoor};
    for stale in [true, false] {
        let mut snapshot = fresh_daily();
        if stale { snapshot["readings"][0]["measured_at"] = json!(T0 - 4000.0); }
        let world = World::new(DSFLASH, Some(snapshot));
        let global = &world.duty.global_dir;
        let ledger = global.join(".state").join(walldoor::RECORD);
        if !stale { fs::write(&ledger, "unreadable").unwrap(); }
        world.pass(T0);
        assert!(matches!(read::rest_record(global, SEAT), Reader::Absent));
        assert_eq!(world.entry(), Value::Null);
        if stale {
            fs::write(global.join(".state/money-readers.json"), fresh_daily().to_string()).unwrap();
        } else {
            fs::write(&ledger, "{}").unwrap();
        }
        let lines = world.pass(T0 + 5.0);
        assert!(matches!(read::rest_record(global, SEAT), Reader::Read(r) if r.by == walldoor::BY), "stale={stale}: {lines:?}");
    }
}

#[test]
fn timeless_devin_page_respects_manual_rest_and_door_policy() {
    use crate::{wake::{read, rest, Reader}, walldoor};
    let world = World::new(DSFLASH, Some(fresh_daily()));
    let global = &world.duty.global_dir;
    rest::mark(global, SEAT, "manual", "operator", "owner", None, T0 - 1.0).unwrap();
    world.pass(T0);
    assert!(matches!(read::rest_record(global, SEAT), Reader::Read(r) if r.by == "operator"));
    let disabled = World::new(DSFLASH, Some(fresh_daily()));
    configure(&disabled, walldoor::ENABLED_KEY, json!(false));
    let lines = disabled.pass(T0);
    assert!(matches!(read::rest_record(&disabled.duty.global_dir, SEAT), Reader::Absent), "wall_door=false: {lines:?}");
    assert!(disabled.entry().is_null() || disabled.entry().get("owed_turn").is_some(), "{lines:?}");

    let high_min = World::new(DSFLASH, Some(fresh_daily()));
    configure(&high_min, walldoor::MIN_KEY, json!(86400));
    let lines = high_min.pass(T0);
    assert_eq!(high_min.entry()["hold"], json!("watch"), "below min_s enters watch-only without cover/reroute: {lines:?}");
}

/// (3b) The timeless daily quota wall parks on the meter's reset, and only on it.
#[test]
fn a_devin_quota_wall_parks_on_the_meter_reset_and_never_on_a_guess() {
    let world = World::new(DSFLASH, Some(money(&["devin-other-swe2f", "devin-shared"], DAILY_0800)));
    let lines = world.pass(T0);
    assert!(lines.iter().any(|l| l.contains("08:00") || l.contains("RESTING")), "{lines:?}");
    let entry = world.entry();
    assert!(entry["resumed"].is_null() && entry["released"].is_null(), "{lines:?} {entry} {}", world.facts());
    assert!(entry["until"].as_f64().is_some_and(|u| u >= DAILY_0800), "{entry}");
    let host = TypingHost { sends: RefCell::new(Vec::new()) };
    let woke = world.wake(&host, DAILY_0800 + 120.0);
    assert!(woke.iter().any(|l| l.contains("typed its first line") || l.contains("resumed")), "{woke:?}");
    assert_eq!(host.sends.borrow().len(), 1);

    // UNKNOWN: no snapshot, or a reading for another account's credential: no park, no date.
    for money in [None, Some(money(&["someone-else"], DAILY_0800))] {
        let blind = World::new(DSFLASH, money);
        let lines = blind.pass(T0);
        assert!(!lines.iter().any(|l| l.contains("watched until") || l.contains("owes its turn")), "{lines:?}");
        assert_eq!(blind.entry(), Value::Null, "{lines:?}");
    }
}

#[test]
fn wall_park_posts_one_fyi_notice_to_project_room_per_episode() {
    let (wide, wide_now, wide_reset) = swe21_now();
    let narrow_now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
    let narrow_reset = ((narrow_now + 40.0 * 60.0) / 60.0).floor() * 60.0;
    let narrow_clock = crate::health::clock_hm(narrow_reset).trim_end_matches('Z').to_owned();
    let narrow = NARROW_DEVIN_1217.replace("12:01 UTC", &format!("{narrow_clock} UTC"));
    for (tag, pane, now, reset) in [
        ("wide-1213", wide.as_str(), wide_now, wide_reset),
        ("narrow-1217", narrow.as_str(), narrow_now, narrow_reset),
    ] {
        let mut world = World::new(pane, None);
        let posted: Arc<std::sync::Mutex<Vec<(String, String, String)>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = Arc::clone(&posted);
        world.duty.room_post = Some(Arc::new(move |room: &str, text: &str, key: &str| {
            sink.lock().unwrap().push((room.to_owned(), text.to_owned(), key.to_owned()));
            Ok(())
        }));
        world.duty.register().update_map(SEAT, |r| { r.insert("project".into(), json!("fleet")); true }).unwrap();

        // Tick 1: seat enters walldoor watch and posts ONE [FYI] row to its project room.
        let lines = world.pass(now);
        let entry = world.entry();
        assert!(entry["resumed"].is_null() && entry["released"].is_null() && entry["until"] == json!(reset), "{tag}: {lines:?} {entry} {}", world.facts());
        let ep_id = Door::episode_id_of(SEAT, entry.as_object().unwrap());
        let rows = posted.lock().unwrap().clone();
        assert_eq!(rows.len(), 1, "{tag}: expected exactly one project-room notice on park: {rows:?} {lines:?}");
        assert_eq!(rows[0].0, "fleet", "{tag}: must post to the seat's project room: {rows:?}");
        assert!(rows[0].1.starts_with("[FYI] "), "{tag}: must be an [FYI] row: {rows:?}");
        assert!(rows[0].1.contains(SEAT), "{tag}: must name the seat: {rows:?}");
        let reset_hm = crate::health::clock_hm(reset);
        assert!(rows[0].1.contains(&reset_hm), "{tag}: must name the reset {reset_hm}: {rows:?}");
        assert!(rows[0].2.contains(SEAT) && rows[0].2.contains(&ep_id), "{tag}: key must scope to seat + episode: {rows:?}");

        // Tick 2 on the same wall: zero additional posts.
        let _ = world.pass(now + 10.0);
        assert_eq!(posted.lock().unwrap().len(), 1, "{tag}: same episode must not spam on later ticks");

        // Simulated daemon restart (fresh SeatsDuty with empty WallWatcher over same state_root): still zero extra posts.
        let census = world.duty.walk_census();
        let panes = world.duty.read_panes().unwrap();
        let sink2 = Arc::clone(&posted);
        let restarted = SeatsDuty::new(&world.duty.global_dir, &world.duty.state_root, world.duty.chat_dir.clone())
            .with_runtime(world.duty.proc_root.clone(), Arc::new(move |_| census.clone()), Arc::new(move || Ok(panes.clone())))
            .with_room_post(Arc::new(move |room: &str, text: &str, key: &str| {
                sink2.lock().unwrap().push((room.to_owned(), text.to_owned(), key.to_owned()));
                Ok(())
            }));
        let free = || Some(false);
        let _ = restarted.wall_turns(now + 20.0, None, Some(&free));
        assert_eq!(posted.lock().unwrap().len(), 1, "{tag}: restart over already-parked episode must not re-post");
    }

    // Control: a seat with no project field still parks cleanly and posts nothing.
    let mut no_proj = World::new(&narrow, None);
    let np_posted: Arc<std::sync::Mutex<Vec<(String, String, String)>>> = Arc::new(std::sync::Mutex::new(Vec::new()));
    let np_sink = Arc::clone(&np_posted);
    no_proj.duty.room_post = Some(Arc::new(move |room: &str, text: &str, key: &str| {
        np_sink.lock().unwrap().push((room.to_owned(), text.to_owned(), key.to_owned()));
        Ok(())
    }));
    let _ = no_proj.pass(narrow_now);
    assert!(no_proj.entry()["resumed"].is_null() && no_proj.entry()["until"].is_number());
    assert!(np_posted.lock().unwrap().is_empty(), "no project room -> no room post");
}

/// The five-second pass wakes a due watch. It holds no lane ledger and no reader of a home's login, so what the wall door
/// owes any OTHER seat (its lanes offered on, its home's move) waits for the door's own tick, which holds both.
// danger: lost-data: a walled seat's lanes are marked offered while nothing was posted.
#[test]
fn a_due_watch_leaves_another_seats_cover_and_wake_to_the_doors_own_tick() {
    let world = World::new("idle\n", None);
    let global = world.duty.global().to_owned();
    let (now, end) = (T0, T0 + 86_400.0);
    let rested = crate::wake::rest::mark(&global, "claude-a", "walled", crate::walldoor::BY, crate::walldoor::ROLE, Some(end), now - 900.0).unwrap();
    let watched = crate::wake::rest::mark(&global, SEAT, "walled", crate::walldoor::BY, crate::walldoor::ROLE, Some(now - 60.0), now - 3600.0).unwrap();
    fs::write(global.join(".state/wall-door.json"), json!({
        "claude-a": {"until": end, "resume_at": end, "since": now - 900.0, "rest_at": rested.at, "cover_at": now - 600.0, "stopped": true, "resumed": null, "released": null},
        SEAT: {"until": now - 60.0, "resume_at": now - 60.0, "since": now - 3600.0, "rest_at": watched.at, "watch_only": true, "stopped": false, "resumed": null, "released": null},
    }).to_string()).unwrap();
    let lines = world.pass(now);
    assert!(lines.iter().any(|l| l.starts_with(SEAT)), "control: the due watch was woken: {lines:?}");
    let other = Door::new(&global).held().unwrap()["claude-a"].clone();
    assert_eq!(other["cover_at"], json!(now - 600.0), "its cover is still owed: {other} {lines:?}");
    assert!(other.get("lanes_why").is_none(), "{other}");
}

/// `fleet seat park` on a seat a person rested, or put down, changes nothing: the door's rest would end by itself at its
/// date and bring back a seat its owner had paused.
// danger: reached-people: an owner's open-ended pause replaced by a dated wall rest.
#[test]
fn park_never_replaces_a_persons_rest_or_a_seat_put_down() {
    struct Open;
    impl fleetd_infra::duty::Roster for Open { fn known(&self, _: &str) -> Option<bool> { None } }
    for down in [false, true] {
        let world = World::new("idle\n", None);
        let global = world.duty.global().to_owned();
        world.duty.register().update_map(SEAT, |r| {
            r.insert("harness".into(), json!("claude-native"));
            if down { r.insert("desired_down".into(), json!({"by": "operator"})); }
            true
        }).unwrap();
        if !down { crate::wake::rest::mark(&global, SEAT, "paused", "operator", "owner", None, T0 - 60.0).unwrap(); }
        let caller = json!({"name": "a-lead", "capabilities": ["seats.manage"]});
        let request = Map::from_iter([("op".into(), json!(WORDS_OP)), ("words".into(), json!(["seat", "park", SEAT]))]);
        let call = Call { op: WORDS_OP, request: &request, caller: Some(&caller), roster: &Open, deadline: std::time::Instant::now() + std::time::Duration::from_secs(30) };
        let ans = world.duty.seat_park_at(&call, "park", &[SEAT.to_owned(), "--until".into(), "6h".into()], T0);
        assert_ne!(ans.rc, 0, "down {down}: {ans:?}");
        assert!(world.entry().is_null(), "down {down}: {}", world.entry());
        match crate::wake::read::rest_record(&global, SEAT) {
            crate::wake::Reader::Read(r) => assert!(!down && r.by == "operator" && r.until.is_none() && r.ended.is_none(), "{r:?}"),
            other => assert!(down, "{other:?}"),
        }
    }
}
