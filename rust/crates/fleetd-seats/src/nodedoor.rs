//! The duty's door to crate::nodedrain: `fleet seat drain` and `fleet seat return` over the register, the rest record, the
//! queued relaunch, the relaunch verb and the census, and the seat waker's look over each node with work
//! ([`SeatsDuty::node_drains_as_kernel`]). The pure plan and its custody are crate::nodedrain's; this file binds its
//! [`Ports`] to the live system and reads its settings.

use super::{as_kernel, between_turns, end_seat_pane, queue_relaunch, require_manage, seat_relaunch, DutyHostSettings, SeatsDuty};
use crate::host::Settings;
use crate::nodedrain::{self as nd, Ports};
use crate::wake::rest::RestRecord;
use crate::wake::Reader;
use fleetd_infra::duty::{Call, CliAnswer};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub(super) const DRAIN_USAGE: &str = "usage: fleet seat drain --node N [--gen G] [--because TEXT] [--force] [--dry-run] | fleet seat drain --node N --status\n  Puts every live seat whose process runs on node N, or whose model N serves (seats.node_endpoint_families), under\n  maintenance: its resume recipe recorded, an open-ended rest \"maintenance N <gen>\", and its stop queued at its turn end\n  by the seat waker's next look (--force queues it while its background work runs). The gen is the node's maintenance\n  hold's (fab maint, seats.node_hold_dir), else --gen, else minted. --dry-run changes nothing. The seat waker opens the same
  drain itself when the node's hold marker names a drain gen (seats.node_hold_follow), and returns that one once it clears.";
pub(super) const RETURN_USAGE: &str = "usage: fleet seat return --node N [--gen G] [--dry-run] | fleet seat return --node N --status\n  Brings node N's drained seats back, tier by tier in seats.node_return_order, and clears each one's maintenance only once\n  its chat waiter, carry plugin and face are back (seats.node_return_checks). A gen other than the drain's, or a node\n  hold naming another gen, is refused. --dry-run prints the order and changes nothing. A drain the seat waker opened from the
  node's hold marker is returned by the waker once the marker clears or expires; a drain opened by hand is returned only here.";

/// The settings a drain and a return run on, each read through the host settings (the file, else the shipped default).
fn config(duty: &SeatsDuty) -> nd::Config {
    let hs = DutyHostSettings { global: &duty.global_dir, state_root: &duty.state_root };
    let words = |v: &Value| v.as_array().map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect::<Vec<_>>()).unwrap_or_default();
    let mut endpoint_families: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for word in hs.get(nd::KEY_ENDPOINT_FAMILIES).map(|v| words(&v)).unwrap_or_default() {
        if let Some((node, family)) = word.split_once(':').filter(|(n, f)| !n.is_empty() && !f.is_empty()) {
            endpoint_families.entry(node.to_owned()).or_default().push(family.to_owned());
        }
    }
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

fn now() -> f64 { UtcTimestamp::now().map(|t| t.as_unix_f64()).unwrap_or(0.0) }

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

    fn carry_dir(&self) -> Option<String> { self.settings().text("carry.plugin_dir").ok().filter(|d| !d.is_empty()) }

    fn stale_roots(&self) -> Vec<PathBuf> {
        let global = &self.duty.global_dir;
        self.settings().get(nd::KEY_STALE_ROOTS).ok().and_then(|v| v.as_array().cloned()).unwrap_or_default().iter().filter_map(Value::as_str)
            .filter(|r| !r.is_empty()).map(|r| if Path::new(r).is_absolute() { PathBuf::from(r) } else { global.join(r) }).collect()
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
            Ok(dir) => nd::node_hold(&dir, node, now()),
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
        let waiter = crate::census::seat_waiter_with_lazy_options(&crate::census::RealProc { root: self.duty.proc_root.clone() }, seat, || self.duty.walk_options());
        recipe.insert(nd::CHECK_WAITER.into(), Value::Bool(matches!(waiter, Ok(Some(_)))));
        let plan = as_kernel(&self.by, |call| seat_relaunch(self.duty, call, &[seat.to_owned(), "--dry-run".to_owned()]));
        recipe.insert("start".into(), Value::from(plan.lines.into_iter().chain(plan.notes).collect::<Vec<_>>().join(" ")));
        recipe
    }

    fn mark_rest(&mut self, seat: &str, because: &str, maintenance: Value) -> Result<RestRecord, String> {
        let at = now();
        let mut extra = Map::new();
        extra.insert(nd::MAINTENANCE.into(), maintenance);
        let rec = crate::wake::rest::mark_with(&self.duty.global_dir, seat, because, &self.by, "owner", None, at, extra)?;
        let _ = crate::notes::leave_rest(&self.duty.global_dir, seat, &self.by, because, at);
        Ok(rec)
    }

    fn end_rest(&mut self, seat: &str, because: &str) -> Result<(), String> {
        self.duty.rest_end(seat, &self.by, "owner", Some(because), now())?;
        let _ = crate::notes::forget_rest(&self.duty.global_dir, seat);
        Ok(())
    }

    fn stop_at_turn_end(&mut self, seat: &str, record: &Map<String, Value>, force: bool) -> Result<String, String> {
        let duty = self.duty;
        if record.get("harness").and_then(Value::as_str) == Some(crate::recipe::VENDOR_CLI) {
            // No vendor CLI is measured to hold a typed exit to its turn end, so it is stopped only between turns; the
            // next look asks again while its turn runs.
            between_turns(duty, seat).map_err(|why| format!("its turn has not ended ({why}); a vendor CLI is stopped only between turns, and the next look asks again"))?;
            return end_seat_pane(duty, seat, record, "drain").map(|stopped| if stopped { "stopped between turns".to_owned() } else { "already stopped".to_owned() });
        }
        let exit = crate::relaunchstop::exit_text(record, &self.settings());
        let census = duty.walk_census();
        let ans = as_kernel(&self.by, |call| queue_relaunch(duty, call, seat, record, &census, &[seat.to_owned()], exit.as_deref(), force));
        let said = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
        if ans.rc == 0 { Ok(format!("queued ({said})")) } else { Err(said) }
    }

    fn start(&mut self, seat: &str) -> Result<String, String> {
        // The drain's queued relaunch is held by the maintenance rest; the return starts the seat itself, in order.
        crate::relaunchqueue::remove(&self.duty.state_root.join("seats"), seat);
        let (ans, _) = self.duty.relaunch_as_kernel(&self.by, &[seat.to_owned()]);
        let said = ans.lines.into_iter().chain(ans.notes).collect::<Vec<_>>().join(" ");
        if ans.rc == 0 { Ok(said) } else { Err(said) }
    }

    fn check(&mut self, seat: &str, recipe: &Map<String, Value>, checks: &[String]) -> Vec<String> {
        let census = self.duty.walk_census();
        let pid = Self::main_pid(&census, seat);
        let had = |k: &str| recipe.get(k).and_then(Value::as_bool) == Some(true);
        let mut failures = Vec::new();
        for check in checks {
            match check.as_str() {
                nd::CHECK_WAITER if had(nd::CHECK_WAITER) => match crate::census::seat_waiter_with_lazy_options(&crate::census::RealProc { root: self.duty.proc_root.clone() }, seat, || self.duty.walk_options()) {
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
                        None => failures.push("carry.plugin_dir does not read, so its carry is UNKNOWN".to_owned()),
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

    fn now(&mut self) -> f64 { now() }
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
        if let Err(denied) = require_manage(duty, call, &label, None) { return denied; }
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
