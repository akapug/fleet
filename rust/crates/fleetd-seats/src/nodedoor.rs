//! The duty's door to crate::nodedrain: `fleet seat drain` and `fleet seat return` over the register, the rest record, the
//! queued relaunch, the relaunch verb and the census, and the seat waker's look over each node with work
//! ([`SeatsDuty::node_drains_as_kernel`]). The pure plan and its custody are crate::nodedrain's; this file binds its
//! [`Ports`] to the live system and reads its settings.

use super::{as_kernel, between_turns, end_seat_pane, queue_relaunch, seat_relaunch, DrainRest, DutyHostSettings, SeatsDuty};
use crate::host::Settings;
use crate::nodedrain::{self as nd, Ports};
use crate::wake::rest::RestRecord;
use crate::wake::Reader;
use fleetd_infra::duty::{Call, CliAnswer};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

pub(super) const DRAIN_USAGE: &str = "usage: fleet seat drain --node N [--gen G] [--because TEXT] [--force] [--dry-run] | fleet seat drain --node N --status\n  Puts every live seat whose process runs on node N, or whose model N serves (seats.node_endpoint_families) and no\n  other node that serves it is up, under maintenance: its resume recipe recorded, an open-ended rest \"maintenance N <gen>\", and its stop queued at its turn end\n  by the seat waker's next look (--force queues it while its background work runs). The gen is the node's maintenance\n  hold's (fab maint, seats.node_hold_dir), else --gen, else minted. --dry-run changes nothing. The seat waker opens the same
  drain itself when the node's hold marker names a drain gen (seats.node_hold_follow), and returns that one once it clears.";
pub(super) const RETURN_USAGE: &str = "usage: fleet seat return --node N [--gen G] [--dry-run] | fleet seat return --node N --status\n  Brings node N's drained seats back, tier by tier in seats.node_return_order, and clears each one's maintenance only once\n  its chat waiter, carry plugin and face are back (seats.node_return_checks). A gen other than the drain's, or a node\n  hold naming another gen, is refused. --dry-run prints the order and changes nothing. A drain the seat waker opened from the
  node's hold marker is returned by the waker once the marker clears or expires; a drain opened by hand is returned only here.";

/// The settings a drain and a return run on, each read through the host settings (the file, else the shipped default).
fn config(duty: &SeatsDuty) -> nd::Config {
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let words = |v: &Value| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()).unwrap_or_default();
    let endpoint_families = nd::endpoint_families(&hs.get(nd::KEY_ENDPOINT_FAMILIES).map(|v| words(&v)).unwrap_or_default());
    let mut here: Vec<String> = vec!["hub".into(), "local".into()];
    here.extend(hs.text("fabd_node.host").ok().filter(|h| !h.is_empty()));
    if let Ok(Some(name)) = crate::wake::read::read_regular(&duty.proc_root.join("sys/kernel/hostname")) {
        here.extend(Some(String::from_utf8_lossy(&name).trim().to_owned()).filter(|h| !h.is_empty()));
    }
    nd::Config {
        picking: nd::Picking { here, endpoint_families },
        order: hs.get(nd::KEY_RETURN_ORDER).map(|v| words(&v)).unwrap_or_default(),
        checks: hs.get(nd::KEY_RETURN_CHECKS).map(|v| words(&v)).unwrap_or_default(),
        check_s: hs.number(nd::KEY_RETURN_CHECK_S).unwrap_or(180.0).max(0.0),
        batch: hs.count(nd::KEY_RETURN_BATCH).unwrap_or(4).max(1) as usize,
    }
}

impl SeatsDuty {
    pub(crate) fn boot_stagger_config(&self) -> nd::Config { config(self) }

    pub(crate) fn boot_resume_tries(&self) -> usize {
        DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }
            .count(crate::wake::boot::TRIES_KEY).unwrap_or(2) as usize
    }

    /// Both automatic boot callers read the same choice, and respect the existing global off switch.
    pub(crate) fn boot_auto(&self) -> bool {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        hs.get("seats.seat_wake").is_ok_and(|v| v == Value::Bool(true))
            && hs.text(crate::waketick::BOOT_MODE).is_ok_and(|mode| mode == "auto")
    }
}

/// The live system behind [`Ports`], acting as `by`.
struct DutyPorts<'a> {
    duty: &'a SeatsDuty,
    by: String,
    census: Option<crate::census::Census>,
}

impl<'a> DutyPorts<'a> {
    fn new(duty: &'a SeatsDuty, by: &str) -> Self { Self { duty, by: by.to_owned(), census: None } }

    fn census(&mut self) -> &crate::census::Census {
        let duty = self.duty;
        self.census.get_or_insert_with(|| duty.walk_census())
    }

    fn settings(&self) -> DutyHostSettings<'a> { DutyHostSettings { global: &self.duty.global_dir, state_root: &self.duty.state_root } }

    /// The seat's main (non-child) live pid in a fresh census.
    fn main_pid(census: &crate::census::Census, seat: &str) -> Option<i32> {
        let pids = census.by_seat.get(seat)?;
        census.rows.iter().find(|r| pids.contains(&r.pid) && !r.child).map(|r| r.pid)
    }

    fn proc_words(&self, pid: i32, name: &str) -> Option<Vec<u8>> {
        crate::wake::read::read_regular(&self.duty.proc_root.join(pid.to_string()).join(name)).ok().flatten()
    }

    fn plugin_dirs(&self, pid: i32) -> Option<String> {
        let env = crate::wake::waiters::env_of(&self.proc_words(pid, "environ")?);
        env.get(super::start_env::PLUGIN_DIRS_ENV).cloned()
    }

    /// `carry.plugin_dir` is none: no seat loads the plugin, so none is missing it.
    fn carry_off(&self) -> bool { super::settings::start_settings_map(&self.duty.global_dir).is_ok_and(|s| super::start_env::carry_off(&s)) }

    /// The carry folder a start hands the harness (start_env::carry_folder: `carry.plugin_dir`, else the release's own,
    /// a sealed one moved to its writable copy), so a seat loading the copy proves its carry.
    fn carry_dir(&self) -> Option<String> {
        let settings = super::settings::start_settings_map(&self.duty.global_dir).ok()?;
        Some(super::start_env::carry_folder(&self.duty.global_dir, &settings)).filter(|d| !d.is_empty())
    }

    fn stale_roots(&self) -> Vec<PathBuf> {
        let global = &self.duty.global_dir;
        self.settings().get(nd::KEY_STALE_ROOTS).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().filter_map(Value::as_str)
            .filter(|r| !r.is_empty()).map(|r| if Path::new(r).is_absolute() { PathBuf::from(r) } else { global.join(r) }).collect()
    }

    fn stop_with_drain_rest(&mut self, seat: &str, record: &Map<String, Value>, force: bool, drain_rest: Option<DrainRest<'_>>) -> Result<String, String> {
        let duty = self.duty;
        if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
            // A vendor CLI is stopped only between turns; the next look asks again while its turn runs.
            between_turns(duty, seat).map_err(|why| format!("its turn has not ended ({why}); a vendor CLI is stopped only between turns, and the next look asks again"))?;
            return end_seat_pane(duty, seat, record, "drain", &|| Ok(()), false).map(|stopped| stopped.map_or_else(|| "already stopped".to_owned(), |left| ["stopped between turns".to_owned()].into_iter().chain(left).collect::<Vec<_>>().join("; ")));
        }
        let exit = crate::relaunchstop::exit_text(record, &self.settings());
        let census = self.census().clone();
        let ans = as_kernel(&self.by, |call| queue_relaunch(duty, call, seat, record, &census, &[seat.to_owned()], exit.as_deref(), force, drain_rest));
        let said = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
        if ans.rc == 0 { Ok(format!("queued ({said})")) } else { Err(said) }
    }
}

/// `seats.node_hold_dir`, expanded: an absolute path, or ~/ under HOME.
fn hold_dir(hs: &DutyHostSettings<'_>) -> Result<PathBuf, String> {
    let raw = hs.text(nd::KEY_HOLD_DIR).unwrap_or_default();
    match raw.strip_prefix("~/") {
        Some(tail) => match std::env::var("HOME") {
            Ok(home) if !home.is_empty() => Ok(Path::new(&home).join(tail)),
            _ => Err(format!("{} is {raw} and HOME is unset", nd::KEY_HOLD_DIR)),
        },
        None if Path::new(&raw).is_absolute() => Ok(PathBuf::from(&raw)),
        None => Err(format!("{} is {raw:?}, not an absolute or ~/ path", nd::KEY_HOLD_DIR)),
    }
}

impl Ports for DutyPorts<'_> {
    fn hold(&mut self, node: &str) -> nd::NodeHold {
        match hold_dir(&self.settings()) {
            Ok(dir) => nd::node_hold(&dir, node, crate::record::now_epoch()),
            Err(why) => nd::NodeHold::Unreadable(why),
        }
    }

    fn records(&mut self) -> Result<BTreeMap<String, Map<String, Value>>, String> { self.duty.records() }

    fn live(&mut self, seat: &str, record: &Map<String, Value>) -> Option<bool> {
        let proc_root = self.duty.proc_root.clone();
        match crate::wake::relaunch::process_gone(seat, record, self.census(), &proc_root) {
            crate::wake::relaunch::ProcessGone::Live => Some(true),
            crate::wake::relaunch::ProcessGone::Gone => Some(false),
            crate::wake::relaunch::ProcessGone::Unknown => None,
        }
    }

    fn rest(&mut self, seat: &str) -> Reader<RestRecord> { crate::wake::read::rest_record(&self.duty.global_dir, seat) }

    fn recipe(&mut self, seat: &str, record: &Map<String, Value>) -> Map<String, Value> {
        let mut recipe = Map::new();
        for key in ["session", "config_home", "model", "harness", "family", "provider", "worktree", "handle", "pane_host", "claude_exe", "agent_cmd", "proxy_unit", "face"] {
            if let Some(v) = record.get(key).filter(|v| !v.is_null()) { recipe.insert(key.into(), v.clone()); }
        }
        let pid = Self::main_pid(self.census(), seat);
        if let Some(pid) = pid {
            recipe.insert("pid".into(), Value::from(pid));
            if let Some(argv) = self.proc_words(pid, "cmdline").and_then(|raw| crate::wake::waiters::argv_of(&raw)) { recipe.insert("argv".into(), Value::from(argv)); }
            if let Some(dirs) = self.plugin_dirs(pid) {
                let carry = self.carry_dir().is_some_and(|c| dirs.split(':').any(|d| d == c));
                recipe.insert("plugin_dirs".into(), Value::from(dirs));
                recipe.insert(nd::CHECK_CARRY.into(), Value::Bool(carry));
            }
        }
        let waiter = crate::census::seat_waiter_with_lazy_options(&crate::census::RealProc { root: self.duty.proc_root.clone() }, Some(&self.duty.global_dir), seat, || self.duty.walk_options());
        recipe.insert(nd::CHECK_WAITER.into(), Value::Bool(matches!(waiter, Ok(Some(_)))));
        let plan = as_kernel(&self.by, |call| seat_relaunch(self.duty, call, &[seat.to_owned(), "--dry-run".to_owned()]));
        recipe.insert("start".into(), Value::from(plan.lines.into_iter().chain(plan.notes).collect::<Vec<_>>().join(" ")));
        recipe
    }

    fn mark_rest(&mut self, seat: &str, because: &str, maintenance: Value) -> Result<RestRecord, String> {
        let at = crate::record::now_epoch();
        let mut extra = Map::new();
        extra.insert(nd::MAINTENANCE.into(), maintenance);
        let rec = crate::wake::rest::mark_with(&self.duty.global_dir, seat, because, &self.by, "owner", None, at, extra)?;
        let _ = crate::notes::leave_rest(&self.duty.global_dir, seat, &self.by, because, at);
        Ok(rec)
    }

    fn end_rest(&mut self, seat: &str, because: &str) -> Result<(), String> {
        self.duty.rest_end(seat, &self.by, "owner", Some(because), crate::record::now_epoch())?;
        let _ = crate::notes::forget_rest(&self.duty.global_dir, seat);
        Ok(())
    }

    fn stop_at_turn_end(&mut self, seat: &str, record: &Map<String, Value>, force: bool) -> Result<String, String> {
        self.stop_with_drain_rest(seat, record, force, None)
    }

    fn stop_drain_member(&mut self, seat: &str, record: &Map<String, Value>, force: bool, node: &str, gen: &str, rest_at: Option<f64>) -> Result<String, String> {
        self.stop_with_drain_rest(seat, record, force, Some(DrainRest { node, gen, rest_at }))
    }

    fn start(&mut self, seat: &str) -> Result<String, String> {
        // The drain's queued relaunch is held by the maintenance rest; the return starts the seat itself, in order.
        crate::relaunchqueue::remove(&self.duty.state_root.join("seats"), seat);
        self.census = None;
        let (ans, _) = self.duty.relaunch_as_kernel(&self.by, &[seat.to_owned()]);
        let said = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
        if ans.rc == 0 { Ok(said) } else { Err(said) }
    }

    fn check(&mut self, seat: &str, recipe: &Map<String, Value>, checks: &[String]) -> Vec<String> {
        let pid = Self::main_pid(self.census(), seat);
        let had = |k: &str| recipe.get(k).and_then(Value::as_bool) == Some(true);
        let mut failures = Vec::new();
        for check in checks {
            match check.as_str() {
                nd::CHECK_WAITER if had(nd::CHECK_WAITER) => match crate::census::seat_waiter_with_lazy_options(&crate::census::RealProc { root: self.duty.proc_root.clone() }, Some(&self.duty.global_dir), seat, || self.duty.walk_options()) {
                    Ok(Some(_)) => {}
                    Ok(None) => failures.push("its chat waiter is not armed (census seat_waiter)".to_owned()),
                    Err(e) => failures.push(format!("whether its chat waiter is armed is UNKNOWN ({e})")),
                },
                nd::CHECK_CARRY if had(nd::CHECK_CARRY) => {
                    let Some(pid) = pid else { failures.push("no live process of it carries a plugin list".to_owned()); continue };
                    let dirs = self.plugin_dirs(pid).unwrap_or_default();
                    match self.carry_dir() {
                        Some(carry) if dirs.split(':').any(|d| d == carry) => {}
                        Some(carry) => failures.push(format!("its process {pid} loads no carry plugin {carry} (CLAUDE_CODE_PLUGIN_DIRS={dirs})")),
                        None if self.carry_off() => {}
                        None => failures.push("the carry plugin folder does not resolve (carry.plugin_dir, else the release's own), so its carry is UNKNOWN".to_owned()),
                    }
                    let stale = self.stale_roots();
                    for dir in dirs.split(':').filter(|d| !d.is_empty()) {
                        let real = std::fs::canonicalize(dir).unwrap_or_else(|_| PathBuf::from(dir));
                        if let Some(root) = stale.iter().find(|r| real.starts_with(std::fs::canonicalize(r).unwrap_or_else(|_| (*r).clone()))) {
                            failures.push(format!("its plugin {dir} resolves under the stale release root {} (seats.node_return_stale_roots)", root.display()));
                        }
                    }
                    if let Some(home) = recipe.get("config_home").and_then(Value::as_str) {
                        let settings = crate::wake::read::read_regular(&Path::new(home).join("settings.json")).ok().flatten().map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
                        if let Some(root) = stale.iter().find(|r| settings.contains(&*r.to_string_lossy())) {
                            failures.push(format!("its hooks in {home}/settings.json name the stale release root {}", root.display()));
                        }
                    }
                }
                nd::CHECK_FACE if recipe.get("face").and_then(Value::as_str).is_some_and(|f| !f.is_empty()) => {
                    let (read, unchecked) = self.duty.faces_now();
                    match read {
                        crate::identity::FacesRead::Read(rows) if rows.values().any(|r| r.name.as_deref() == Some(seat) && r.face.as_deref().is_some_and(|f| !f.is_empty())) => {}
                        crate::identity::FacesRead::Unreadable(why) => failures.push(format!("its face is UNKNOWN: the faces file did not read ({why})")),
                        _ => failures.push(unchecked.map_or_else(|| "it wears no face (fleet seat faces)".to_owned(), |why| format!("its face is UNKNOWN: {why}"))),
                    }
                }
                nd::CHECK_WAITER | nd::CHECK_CARRY | nd::CHECK_FACE => {}
                other => failures.push(format!("{} names {other}, which no check answers", nd::KEY_RETURN_CHECKS)),
            }
        }
        failures
    }

    fn now(&mut self) -> f64 { crate::record::now_epoch() }
}

/// The words of one verb: the flags it takes, or a usage refusal.
struct Words { node: String, because: Option<String>, gen: Option<String>, dry: bool, force: bool, status: bool }

fn parse(verb: &str, rest: &[String]) -> Result<Words, String> {
    let usage = if verb == "drain" { DRAIN_USAGE } else { RETURN_USAGE };
    let mut w = Words { node: String::new(), because: None, gen: None, dry: false, force: false, status: false };
    let mut i = 0;
    while i < rest.len() {
        let value = |i: usize| rest.get(i + 1).filter(|v| !v.starts_with("--")).cloned().ok_or_else(|| format!("fleet seat {verb}: {} wants one value\n{usage}", rest[i]));
        match rest[i].as_str() {
            "--node" => { w.node = value(i)?; i += 1; }
            "--because" if verb == "drain" => { w.because = Some(value(i)?); i += 1; }
            "--gen" => { w.gen = Some(Some(value(i)?).filter(|g| nd::valid_gen(g)).ok_or_else(|| format!("fleet seat {verb}: --gen wants a gen id\n{usage}"))?); i += 1; }
            "--force" if verb == "drain" => w.force = true,
            "--dry-run" => w.dry = true,
            "--status" => w.status = true,
            "--help" | "-h" => return Err(usage.to_owned()),
            other => return Err(format!("fleet seat {verb}: {other} is not a word it takes\n{usage}")),
        }
        i += 1;
    }
    if w.node.is_empty() { return Err(format!("fleet seat {verb}: --node N is required\n{usage}")); }
    if !nd::valid_node(&w.node) { return Err(format!("fleet seat {verb}: {:?} is not a node name\n{usage}", w.node)); }
    Ok(w)
}

fn require_node(duty: &SeatsDuty, call: &Call<'_>, label: &str) -> Result<(), CliAnswer> {
    let held: BTreeSet<String> = call.caller.and_then(|c| c.get("capabilities")).and_then(Value::as_array)
        .into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect();
    if let Ok(true) = duty.may_manage(&held) { return Ok(()); }
    let actor = call.caller_text("name");
    match duty.may_drain_node(&held) {
        Ok(true) => Ok(()),
        Ok(false) => Err(CliAnswer::refuse(2, format!("{label}: refused - {} holds no seats.drain_node and no seats.manage; ask {}", actor.unwrap_or("caller"), super::teams::whom_to_ask(duty, actor, None)))),
        Err(err) => Err(CliAnswer::refuse(1, format!("{label}: refused - {}", err.detail.unwrap_or_else(|| err.reason.to_owned())))),
    }
}

/// `fleet seat drain ...` and `fleet seat return ...`.
pub(super) fn serve(duty: &SeatsDuty, call: &Call<'_>, verb: &str, rest: &[String]) -> CliAnswer {
    let w = match parse(verb, rest) { Ok(w) => w, Err(usage) => return CliAnswer::refuse(2, usage) };
    if w.status {
        return match nd::read_latest(&duty.global_dir, &w.node) {
            Reader::Read(m) => CliAnswer::out(0, nd::status_lines(&m)),
            Reader::Absent => CliAnswer::out(0, vec![format!("{}: no drain recorded", w.node)]),
            Reader::Unknown(why) => CliAnswer::refuse(1, format!("fleet seat {verb}: the {} drain record is UNKNOWN ({why})", w.node)),
        };
    }
    let label = format!("fleet seat {verb}");
    if !w.dry {
        if let Err(denied) = require_node(duty, call, &label) { return denied; }
    }
    let by = call.caller_text("name").unwrap_or("owner").to_owned();
    let cfg = config(duty);
    let mut ports = DutyPorts::new(duty, &by);
    let done = if verb == "drain" {
        let because = w.because.clone().unwrap_or_else(|| "node maintenance".to_owned());
        nd::drain(&mut ports, &duty.global_dir, &w.node, w.gen.as_deref(), &because, &by, &cfg, w.force, w.dry, None)
    } else {
        nd::request_return(&mut ports, &duty.global_dir, &w.node, w.gen.as_deref(), &by, &cfg, w.dry)
    };
    match done {
        Ok(report) => CliAnswer::out(if report.failed { 1 } else { 0 }, report.lines),
        Err(why) => CliAnswer::refuse(1, format!("{label}: {why}")),
    }
}

/// Whether `fleet seat drain|return ...` writes (the router's `seat_writes`): not for help, a plan or a status read.
pub(super) fn writes(rest: &[String]) -> bool {
    !rest.iter().any(|w| matches!(w.as_str(), "--dry-run" | "--status" | "--help" | "-h"))
}

impl SeatsDuty {
    /// The seat waker's look over node maintenance, as the waker's own act holding seats.manage: first each node's hold
    /// marker (crate::nodedrain::follow_hold: a marker naming a drain gen opens that drain, a cleared one returns the drain
    /// it opened), then every node drain with work (crate::nodedrain::step). At rest it is one listdir of the marker
    /// directory and one of `.state/node-drain`; `seats.node_hold_follow` false, or no marker directory, skips the first.
    pub fn node_drains_as_kernel(&self) -> Vec<String> {
        let hs = DutyHostSettings { global: &self.global_dir, state_root: &self.state_root };
        // A switch that drains seats is off when it does not read: an unreadable setting starts no drain.
        let held = match (hs.flag(nd::KEY_HOLD_FOLLOW).unwrap_or(false), hold_dir(&hs)) {
            (true, Ok(dir)) => nd::nodes_to_follow(&self.global_dir, &dir),
            _ => Vec::new(),
        };
        let mut said = Vec::new();
        let mut cfg = None;
        for node in &held {
            let cfg = cfg.get_or_insert_with(|| config(self));
            let mut ports = DutyPorts::new(self, crate::waketick::SENDER);
            said.extend(nd::follow_hold(&mut ports, &self.global_dir, node, crate::waketick::SENDER, cfg));
        }
        let nodes = nd::nodes_with_work(&self.global_dir);
        if nodes.is_empty() { return said; }
        let cfg = cfg.get_or_insert_with(|| config(self));
        said.extend(nodes.iter().flat_map(|node| {
            let mut ports = DutyPorts::new(self, crate::waketick::SENDER);
            nd::step(&mut ports, &self.global_dir, node, cfg)
        }));
        said
    }
}

#[cfg(test)]
mod drain_stop_tests {
    use super::*;
    use crate::census::{Census, Kind, Row};
    use crate::host::{Draft, DraftState, HostError, Pane, PaneHost, Start};
    use crate::identity;
    use fleetd_infra::duty::{Duty, WORDS_OP};
    use serde_json::json;
    use std::collections::BTreeMap;
    use std::io::Write;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    const NODE: &str = "gpu-a";
    const SEAT: &str = "worker-a";
    const PANE: &str = "term_worker_a";
    const SESSION: &str = "01a27a8f-235c-7550-acfb-c94c90615b21";
    const PID: i32 = 13082;
    const GEN: &str = "d1797679801189-df3b53";

    #[derive(Clone, Default)]
    struct FakeHost {
        typed: Arc<Mutex<Vec<String>>>,
    }

    impl PaneHost for FakeHost {
        fn name(&self) -> &str { "orca" }
        fn present(&self) -> bool { true }
        fn list(&self, _: Option<f64>) -> Result<Vec<Pane>, HostError> {
            Ok(vec![Pane {
                handle: PANE.into(),
                alive: true,
                leader: Some(i64::from(PID)),
                agent: Some("claude".into()),
                ..Pane::default()
            }])
        }
        fn start(&self, _: &Start) -> Result<String, HostError> { panic!("no start expected") }
        fn tail(&self, _: &str, _: usize) -> Result<String, HostError> { Ok("> \n".into()) }
        fn stop(&self, _: &str) -> Result<(), HostError> { panic!("no stop expected") }
        fn draft(&self, _: &str) -> Option<Draft> { Some(Ok((String::new(), DraftState::String))) }
        fn send(&self, handle: &str, text: &str, enter: bool) -> Result<(), HostError> {
            assert_eq!(handle, PANE);
            self.typed.lock().unwrap().push(format!("send {text:?} enter={enter}"));
            Ok(())
        }
        fn conditional_send(&self) -> bool { true }
        fn send_fold_input(&self, pane: &str, leader: i64, expected: &str, text: &str, enter: bool) -> Result<bool, HostError> {
            if pane != PANE || leader != i64::from(PID) || !expected.is_empty() {
                return Ok(false);
            }
            self.typed.lock().unwrap().push(format!("line {text:?} enter={enter}"));
            Ok(true)
        }
    }

    struct DrainFixture {
        root: PathBuf,
        global: PathBuf,
        duty: SeatsDuty,
        typed: Arc<Mutex<Vec<String>>>,
        walks: Arc<AtomicUsize>,
    }

    impl DrainFixture {
        fn new(tag: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let n = SEQ.fetch_add(1, Ordering::Relaxed);
            let root = std::env::temp_dir().join(format!("g5-t14093-nodedoor-{tag}-{}-{n}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            let global = root.join("_global");
            let state = global.join("front");
            let proc_root = root.join("proc");
            let cfg_home = root.join("cfg");
            let proj_dir = cfg_home.join("projects").join("-work-seat");
            let holds_dir = root.join("fab-maint");
            for d in [&global.join(".state"), &state.join("seats"), &proc_root.join(PID.to_string()), &proj_dir, &holds_dir] {
                std::fs::create_dir_all(d).unwrap();
            }
            // Write a >4 MiB transcript so any full rescan shows up clearly in this thread's read bytes.
            {
                let mut f = std::fs::File::create(proj_dir.join(format!("{SESSION}.jsonl"))).unwrap();
                let pad = "p".repeat(4096);
                let line = format!("{}\n", json!({"type": "progress", "data": pad}));
                for _ in 0..1024 {
                    f.write_all(line.as_bytes()).unwrap();
                }
            }
            // Fake /proc/<PID>/stat so custody_pane sees the live seat process.
            std::fs::write(
                proc_root.join(PID.to_string()).join("stat"),
                format!("{PID} (claude) S 1 {PID} {PID} 0 -1 4194560 0 0 0 0 0 0 0 0 20 0 1 0 4385504 100 200\n"),
            ).unwrap();
            std::fs::write(
                global.join("settings.json"),
                json!({
                    "seats.node_hold_follow": true,
                    "seats.node_hold_dir": holds_dir.to_string_lossy(),
                    "seats.node_endpoint_families": [format!("{NODE}:qwen4")],
                    "seats.presence_settle_s": 0.0,
                    "seats.submit_settle_s": 0.0,
                    "seats.relaunch_now_exit_text": "/exit"
                }).to_string(),
            ).unwrap();
            // Active maintenance hold marker for NODE with a drain_gen far in the future.
            std::fs::write(
                holds_dir.join(NODE),
                format!("{} drain_gen={GEN} nightly rest [fabd node hold]\n", crate::record::now_epoch() as i64 + 3600),
            ).unwrap();
            let mut rec = json!({
                "v": 2,
                "seat": SEAT,
                "harness": "claude-proxy",
                "family": "qwen4",
                "provider": "qwen4",
                "config_home": cfg_home.to_string_lossy(),
                "session": SESSION,
                "session_pid": PID,
                "session_pid_identity": "proc:4385504",
                "pane_host": "orca",
                "handle": PANE,
            });
            let census = Census {
                rows: vec![Row {
                    pid: PID,
                    ppid: 1,
                    starttime: 4385504,
                    comm: "claude".into(),
                    kind: Kind::Anthropic,
                    cli: "claude",
                    seat: Some(SEAT.into()),
                    home: Some(cfg_home.to_string_lossy().into_owned()),
                    attribution: "env",
                    session: Some(SESSION.into()),
                    session_via: Some("harness"),
                    family_env: None,
                    session_shared: false,
                    harness_pid: None,
                    cwd: None,
                    pane: Some(PANE.into()),
                    leader: Some(PID),
                    parent_pid: None,
                    headless: false,
                    child: false,
                }],
                by_seat: BTreeMap::from([(SEAT.into(), vec![PID])]),
                ..Census::default()
            };
            let walks = Arc::new(AtomicUsize::new(0));
            let walks_c = Arc::clone(&walks);
            let mut duty = SeatsDuty::new(&global, &state, None).with_runtime(
                proc_root,
                Arc::new(move |_| {
                    walks_c.fetch_add(1, Ordering::SeqCst);
                    census.clone()
                }),
                Arc::new(|| Ok(Vec::new())),
            );
            let host = FakeHost::default();
            let typed = Arc::clone(&host.typed);
            duty.host_fn = Some(Arc::new(move |_| Ok(Box::new(host.clone()) as Box<dyn PaneHost>)));
            crate::record::put_map(&duty.register(), SEAT, rec.as_object_mut().unwrap()).unwrap();
            DrainFixture { root, global, duty, typed, walks }
        }
    }

    impl Drop for DrainFixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn nodedrain_step_types_exit_through_its_own_maintenance_rest_without_double_census() {
        let fx = DrainFixture::new("own-rest");
        // Tick 1: follow_hold opens the node drain (resting the member), then step() queues /exit.
        let said = fx.duty.node_drains_as_kernel();
        let typed = fx.typed.lock().unwrap().clone();
        assert!(
            typed.iter().any(|l| l.contains("/exit")),
            "node_drains_as_kernel must type /exit through its own maintenance rest; typed={typed:?} said={said:?}"
        );
        let Reader::Read(manifest) = nd::read_latest(&fx.global, NODE) else {
            panic!("drain manifest missing");
        };
        let member = manifest.member(SEAT).expect("member present");
        assert!(
            member.stop.starts_with("queued ("),
            "member stop must transition out of pending once /exit is queued, got: {}",
            member.stop
        );
        assert!(!manifest.has_work(), "drained manifest must have no remaining work once stop is queued");

        // Tick 2: nothing left to do (no retry loop, 0 census walks).
        fx.walks.store(0, Ordering::SeqCst);
        let said2 = fx.duty.node_drains_as_kernel();
        assert!(said2.is_empty(), "second tick must be quiet: {said2:?}");
        assert_eq!(fx.walks.load(Ordering::SeqCst), 0, "second tick must walk /proc zero times");
    }

    #[test]
    fn nodedrain_step_still_refuses_when_owner_replaces_maintenance_rest_and_avoids_rescan() {
        let fx = DrainFixture::new("owner-rest");
        // Open drain directly (without stepping yet) so member.stop == "pending".
        let cfg = config(&fx.duty);
        let mut ports = DutyPorts::new(&fx.duty, crate::waketick::SENDER);
        nd::drain(&mut ports, &fx.global, NODE, Some(GEN), "nightly rest", crate::waketick::SENDER, &cfg, false, false, Some(nd::OPENED_BY_HOLD)).unwrap();
        // Now an owner replaces the maintenance rest with their own pause.
        crate::wake::rest::mark(&fx.global, SEAT, "owner debugging", "owner", "owner", None, crate::record::now_epoch() + 1.0).unwrap();

        // Step 1: must NOT type /exit through an owner's own rest (fail-closed!), and must walk census at most once.
        fx.walks.store(0, Ordering::SeqCst);
        let _ = fx.duty.node_drains_as_kernel();
        assert!(fx.typed.lock().unwrap().is_empty(), "must refuse typing when owner replaced maintenance rest");
        assert!(fx.walks.load(Ordering::SeqCst) <= 1, "step() must reuse one census walk, got {}", fx.walks.load(Ordering::SeqCst));

        // Step 2: even when a member genuinely stays pending and retries, incremental transcript cache prevents full rescan.
        let before = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar");
        let _ = fx.duty.node_drains_as_kernel();
        let read_bytes = fleetd_infra::proc::thread_read_bytes().expect("this thread's rchar").saturating_sub(before);
        assert!(
            read_bytes < 512 * 1024,
            "repeat pending step read {read_bytes} bytes (expected < 512 KiB, not a 4+ MiB transcript rescan)"
        );
    }

    impl DrainFixture {
        fn words_as(&self, by: &str, caps: &[&str], words: &[&str]) -> (i64, String) {
            let all: Vec<String> = ["seat".to_owned()].into_iter().chain(words.iter().map(|w| (*w).to_owned())).collect();
            let req = json!({"op": WORDS_OP, "words": all});
            let caller = json!({"name": by, "capabilities": caps});
            let call = fleetd_infra::duty::Call { op: WORDS_OP, request: req.as_object().unwrap(), caller: Some(&caller),
                roster: &NoRoster, deadline: std::time::Instant::now() + std::time::Duration::from_secs(60) };
            let ans = self.duty.call(&call).expect("SeatsDuty::call answered");
            let text = ["lines", "notes"].iter().filter_map(|k| ans.get(*k).and_then(Value::as_array)).flatten()
                .filter_map(Value::as_str).collect::<Vec<_>>().join("\n");
            (ans["rc"].as_i64().unwrap_or(-1), text)
        }
    }

    struct NoRoster;
    impl fleetd_infra::duty::Roster for NoRoster {
        fn known(&self, _: &str) -> Option<bool> { Some(false) }
    }

    #[test]
    fn seats_drain_node_admits_the_two_node_verbs_and_no_other_seat_verb() {
        let fx = DrainFixture::new("verb-table");
        // The table of seat verbs: every word duty 2 answers, under its head.
        let table: Vec<&str> = super::super::seattable::TABLE.iter().flat_map(|(_, verbs)| verbs.iter().map(|v| v.word)).collect();
        for verb in ["drain", "return"] {
            assert!(table.contains(&verb), "`{verb}` must be a word of the seat verb table: {table:?}");
        }
        // The two node verbs, admitted by seats.drain_node alone: each writes its drain record and says so.
        for verb in ["drain", "return"] {
            let words = [verb, "--node", NODE];
            let (rc, text) = fx.words_as("node-rest", &[identity::DRAIN_NODE], &words);
            assert!(rc == 0 || text.contains("no drain"), "`fleet seat {verb}` refused the node's rest service: {text}");
        }
        // drain wrote the record; return reads it back.
        assert!(std::path::Path::new(&fx.global).join(".state/node-drain").join(NODE).join("latest.json").exists(),
            "the drain must write its record before the return can read it");
        let (rc, text) = fx.words_as("node-rest", &[identity::DRAIN_NODE], &["return", "--node", NODE]);
        assert!(rc == 0, "`fleet seat return` refused the node's rest service: {text}");
        // A drain over a live seat sets the phase to returning (its stop is queued at its turn end), and the return says so.
        assert!(text.contains("the seat waker starts them"), "the return must name who brings the seats back: {text}");
        let Reader::Read(manifest) = nd::read_latest(&fx.global, NODE) else { panic!("the drain record must read back") };
        assert_eq!(manifest.phase, nd::RETURNING, "the record must say the node is coming back: {:?}", manifest.phase);
        // Every OTHER writing verb of duty 2 reads seats.manage: a holder of seats.drain_node alone is refused, and the
        // refusal names the right it wanted. Each verb is given the words its own usage demands, so the refusal met is the
        // one about the right, not about the grammar. Only the verbs whose body reads `require_manage`/`may_act` are here:
        // a verb gated elsewhere (seat type reads the pane's own hold, seat window and seat key read other seams) is not
        // part of this right's class.
        let others: &[(&str, &[&str])] = &[
            ("start", &[SEAT]),
            ("stop", &[SEAT]),
            ("relaunch", &[SEAT]),
            ("freeze", &[SEAT, "--until", "1h", "--because", "test"]),
            ("thaw", &[SEAT]),
            ("close", &[SEAT, "--because", "test"]),
            ("archive", &[SEAT, "--because", "test"]),
            ("rehome", &[SEAT, "--config-home", "/tmp/x"]),
        ];
        for (verb, words) in others {
            let all: Vec<&str> = std::iter::once(*verb).chain(words.iter().copied()).collect();
            let (rc, text) = fx.words_as("node-rest", &[identity::DRAIN_NODE], &all);
            assert_eq!(rc, 2, "`fleet seat {verb}` must refuse a holder of seats.drain_node alone: {text}");
            assert!(text.contains("holds no seats.manage"), "the refusal must name seats.manage, {verb}: {text}");
        }
        // The seat's own name is not a right: `fleet seat stop` over a seat it does not manage reads require_act, and
        // seats.drain_node gives no right over agents. A seat that holds no right at all is refused (rc 2) naming the
        // right; the fixture's own seat is stopped by the drain before this call, so its answer here is the drain's own
        // (its pane already closed), never a right this one gave.
        let (rc, text) = fx.words_as("stranger", &[], &["stop", SEAT]);
        assert_eq!(rc, 2, "`fleet seat stop {SEAT}` by a caller that holds no right must be refused: {text}");
        assert!(text.contains("holds no seats.manage"), "the refusal must name seats.manage: {text}");
        let (rc, text) = fx.words_as(SEAT, &[], &["stop", SEAT]);
        assert!(rc != 2 || !text.contains("seats.drain_node"), "`fleet seat stop {SEAT}` by the seat itself must not read seats.drain_node: {text}");
        // The seat's record was never written by any of these calls: the register still holds the seat as it was set.
        let record = fx.duty.register().get_map(SEAT).expect("the register reads").expect("the seat is registered");
        assert_eq!(record.get("seat").and_then(Value::as_str), Some(SEAT), "the seat record must be untouched: {record:?}");
    }

    #[test]
    fn the_refusal_names_the_right_and_a_denied_right_admits_nothing() {
        let fx = DrainFixture::new("refusal");
        // A caller that holds no right: refused by both node verbs, naming seats.manage and seats.drain_node.
        let (rc, text) = fx.words_as("nobody", &[], &["drain", "--node", NODE]);
        assert_eq!(rc, 2, "a caller that holds no right must be refused: {text}");
        assert!(text.contains("holds no seats.drain_node and no seats.manage"), "the refusal must name both rights, drain_node first: {text}");
        // A caller holding only seats.manage: admitted, as today.
        let (rc, text) = fx.words_as("manager", &["seats.manage"], &["drain", "--node", NODE]);
        assert!(rc == 0, "a holder of seats.manage must still be admitted: {text}");
        // seats.denied_capabilities strikes seats.drain_node: a holder of it is refused, as the strike strikes every right.
        std::fs::write(
            fx.global.join("settings.json"),
            json!({"seats.denied_capabilities": [identity::DRAIN_NODE], "seats.node_hold_follow": true,
                   "seats.node_hold_dir": fx.root.join("fab-maint").to_string_lossy()}).to_string(),
        ).unwrap();
        let (rc, text) = fx.words_as("node-rest", &[identity::DRAIN_NODE], &["drain", "--node", NODE]);
        assert_eq!(rc, 2, "a denied seats.drain_node must admit nothing: {text}");
        assert!(text.contains("holds no seats.drain_node and no seats.manage"), "the denial must read as holding no right: {text}");
    }
}
