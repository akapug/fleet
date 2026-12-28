//! The estate half (the selected front verified, the estate lock, the socket and the administrator key) is the
//! caller's: `fleetd_front::tick` binds it and hands this a [`Front`].

use crate::identity::{check_private, role_capabilities, role_grants, SeatKey, ROLE_GRANTS, SCOPED_SET};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

pub const READY_SETTING: &str = "seats.move_front_ready_s";
/// The seconds one `session.whoami` proof of a seat's key may take at the serving release before it reads
/// unasked (prior default of seats.adopt_timeout_s). The pass's own `CALL_TIMEOUT` cap stands beside it.
const ADOPT_TIMEOUT: Duration = Duration::from_secs(60);
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
const READY_GAP: Duration = Duration::from_millis(500);
const HALF_DIR: &str = "public";

/// One call to the front on its own connection, proved by the key file `key`: its answer, or why none came (a dial,
/// a key that will not load, a frame that will not read), which the pass treats as no answer yet.
pub trait Front {
    fn call(&mut self, key: &Path, request: Value, timeout: Duration) -> Result<Value, String>;
}

struct Budget {
    seconds: f64,
    deadline: Instant,
}

impl Budget {
    fn new(seconds: &Value, bounds: (f64, f64)) -> Result<Budget, String> {
        let s = budget_seconds(seconds, bounds)?;
        let Some(deadline) = Duration::try_from_secs_f64(s).ok().and_then(|d| Instant::now().checked_add(d)) else {
            return Err(format!("{READY_SETTING} is out of clock range: {seconds}"));
        };
        Ok(Budget { seconds: s, deadline })
    }
    fn left(&self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }
    fn call_timeout(&self) -> Duration {
        self.left().min(CALL_TIMEOUT)
    }
    fn late(&self) -> bool {
        Instant::now() > self.deadline
    }
    fn pause(&self) {
        std::thread::sleep(self.left().min(READY_GAP));
    }
    fn spent(&self) -> String {
        format!("the {} s budget ({READY_SETTING}) is spent", self.seconds)
    }
}

/// [`READY_SETTING`]'s value in seconds, refused unless a finite number inside the catalog bounds `(min, max)`.
pub fn budget_seconds(seconds: &Value, (min, max): (f64, f64)) -> Result<f64, String> {
    seconds.as_f64().filter(|s| s.is_finite() && *s >= 0.0 && (min..=max).contains(s) && !seconds.is_boolean())
        .ok_or_else(|| format!("{READY_SETTING} must be a finite number inside its catalog bounds [{min}, {max}]: {seconds}"))
}

/// Whose the node `name` is: this front's own box answers to the kernel's host name and to `fabd_node.front_host` (beside
/// `hub`, `local` and no name at all, which [`crate::census::remote_node`] reads). `fabd_node.host` is the node the fab runs
/// on, which the front's box need not be. A host name that cannot be read is no name of this box: its seats are owed, not minted for.
fn is_here(name: &str, setting: &dyn Fn(&str) -> Value, proc_root: &Path) -> bool {
    let kernel = fleetd_infra::fs::read_regular(&proc_root.join("sys/kernel/hostname")).unwrap_or_default();
    let front = setting("fabd_node.front_host");
    [String::from_utf8_lossy(&kernel).trim(), front.as_str().unwrap_or_default()].iter().any(|own| !own.is_empty() && own.eq_ignore_ascii_case(name))
}

/// The other node `record` names as the one its seat runs on, where the seat's key is made; None when it names this box or none.
/// A node that is no name is an error, never "none".
pub(crate) fn other_node(seat: &str, record: &Map<String, Value>, setting: &dyn Fn(&str) -> Value, proc_root: &Path) -> Result<Option<String>, String> {
    if let Some(odd) = record.get("node").filter(|n| !n.is_null() && !n.is_string()) {
        return Err(format!("{seat}'s record names its node as {odd}, which is no name"));
    }
    Ok(crate::census::remote_node(&Value::Object(record.clone())).filter(|node| !is_here(node, setting, proc_root)))
}

/// [`other_node`] of `seat`'s record in the register under `state_root`, read without importing or writing anything.
pub fn recorded_node(global_dir: &Path, state_root: &Path, setting: &dyn Fn(&str) -> Value, proc_root: &Path, seat: &str) -> Result<Option<String>, String> {
    let record = crate::duty::register_at(global_dir, state_root).peek_map(seat).map_err(|e| format!("{seat}'s record does not read: {e}"))?
        .ok_or_else(|| format!("{seat} has no record here to say which node it runs on"))?;
    other_node(seat, &record, setting, proc_root)
}

/// The role word a seat record names (its `role` field, trimmed and lowercased), None when it names none. One reading for
/// every reader of a seat's role: the seat-key check's grants ([`recorded_role`]) and the first turn's purpose line.
pub fn role_word(record: &Map<String, Value>) -> Option<String> {
    record.get("role").and_then(Value::as_str).map(|r| r.trim().to_lowercase()).filter(|r| !r.is_empty())
}

/// [`role_word`] of `seat`'s record in the register under `state_root`, read without importing or writing anything. None
/// when the record names no role or there is no record here: such a seat's key is given the plain seat verbs, never more.
/// A record that does not read is an error, never "no role".
pub fn recorded_role(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Option<String>, String> {
    let record = crate::duty::register_at(global_dir, state_root).peek_map(seat).map_err(|e| format!("{seat}'s record does not read: {e}"))?;
    Ok(record.as_ref().and_then(role_word))
}

/// The area a seat record names (its `area` field, trimmed), None when it names none or the word is empty.
pub fn area_word(record: &Map<String, Value>) -> Option<&str> {
    record.get("area").and_then(Value::as_str).map(str::trim).filter(|a| !a.is_empty())
}

/// [`area_word`] of `seat`'s record in the register under `state_root`, read without importing or writing anything. None
/// when the record names no area or there is no record here: such a seat stands in no area, and a door names that.
/// A record that does not read is an error, never "no area".
pub fn recorded_area(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Option<String>, String> {
    let record = crate::duty::register_at(global_dir, state_root).peek_map(seat).map_err(|e| format!("{seat}'s record does not read: {e}"))?;
    Ok(record.as_ref().and_then(area_word).map(str::to_owned))
}

/// The record field naming which of its role's rights ([`ROLE_GRANTS`]) somebody gave this seat with one explicit word:
/// `--with-rights` on `fleet seat add` or `fleet seat set --role` writes them, `fleet seat set --drop-right` strikes one.
/// An empty list is a role recorded without rights; no field is a role nobody has decided about.
pub const ROLE_RIGHTS: &str = "role_rights";

/// A seat's recorded role, as the seat-key check reads it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Role {
    /// The role word ([`role_word`]).
    pub word: String,
    /// [`ROLE_RIGHTS`]: None when the record says nothing of them.
    pub rights: Option<Vec<String>>,
}

/// [`ROLE_RIGHTS`] of a record; a value that is no list gives nothing.
pub(crate) fn role_rights(record: &Map<String, Value>) -> Option<Vec<String>> {
    record.get(ROLE_RIGHTS).filter(|v| !v.is_null())
        .map(|v| v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect())
}

/// The [`Role`] a record names, None when it names none.
pub(crate) fn role_of(record: &Map<String, Value>) -> Option<Role> {
    role_word(record).map(|word| Role { word, rights: role_rights(record) })
}

/// [`role_of`] `seat`'s record, read as [`recorded_role`] reads it.
pub fn recorded_role_rights(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Option<Role>, String> {
    let record = crate::duty::register_at(global_dir, state_root).peek_map(seat).map_err(|e| format!("{seat}'s record does not read: {e}"))?;
    Ok(record.as_ref().and_then(role_of))
}

/// The one command that gives `seat` the rights of the role `word`.
pub(crate) fn with_rights_command(seat: &str, word: &str) -> String {
    format!("`fleet seat set {seat} --role {word} --with-rights`")
}

fn peek_seat_map(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Option<Map<String, Value>>, String> {
    let mut record = crate::duty::register_at(global_dir, state_root)
        .peek_map(seat)
        .map_err(|e| format!("{seat}'s record does not read: {e}"))?;
    if record.is_none() && state_root != global_dir {
        record = crate::duty::register_at(global_dir, global_dir)
            .peek_map(seat)
            .map_err(|e| format!("{seat}'s record does not read: {e}"))?;
    }
    Ok(record)
}

pub fn recorded_family(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Option<String>, String> {
    Ok(peek_seat_map(global_dir, state_root, seat)?.and_then(|rec| {
        rec.get("family")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|f| !f.is_empty())
            .map(str::to_owned)
    }))
}

/// What a seat's record says of its lending: its project, and why its chats may go to training.
pub type LendingFacts = (Option<String>, Option<String>);

pub fn recorded_lending_facts(global_dir: &Path, state_root: &Path, seat: &str) -> Result<Option<LendingFacts>, String> {
    Ok(peek_seat_map(global_dir, state_root, seat)?.map(|rec| {
        let project = rec.get("project").and_then(Value::as_str).map(str::trim).filter(|p| !p.is_empty()).map(str::to_owned);
        let training = crate::record::chats_to_training_why_map(&rec);
        (project, training)
    }))
}

/// What ends the wait of a seat whose key is made on another node: the command that enrols that key's public half here.
/// The setting holding the seat-key check's command line, the words routes.json's timers `seat_keys` row renders into
/// fleet-seat-keys.service's ExecStart (fleetd-release route_units).
pub const ARGV_SETTING: &str = "seats.key_check_argv";
/// The seconds systemd lets one seat-key check run (the same row's TimeoutStartSec).
pub const TIMEOUT_SETTING: &str = "seats.key_check_timeout_s";

/// The seat-key check's command line as a seat runs it by hand, read from the setting the timer unit renders ([`ARGV_SETTING`]), never a copy of it: `{release}` is the release this binary runs from (its `bin/`'s parent) and `{fleet_home}` is `fleet_home`.
pub fn check_command(setting: &dyn Fn(&str) -> Option<Value>, fleet_home: &Path) -> String {
    let exe = crate::duty::fleetd_word();
    let release = Path::new(&exe).parent().and_then(Path::parent).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let home = fleet_home.to_string_lossy();
    let words: Vec<String> = setting(ARGV_SETTING)
        .as_ref()
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(|w| w.replace("{release}", &release).replace("{fleet_home}", &home)).collect())
        .unwrap_or_default();
    if words.is_empty() {
        return format!("the seat-key check ({ARGV_SETTING} names no command here)");
    }
    match setting(TIMEOUT_SETTING).as_ref().and_then(Value::as_u64) {
        Some(s) => format!("timeout {s} {}", words.join(" ")),
        None => words.join(" "),
    }
}

pub(crate) fn half_command(seat: &str) -> String {
    format!("`{} tick seat_keys --seat {seat} --enrol-only --public-half FILE --apply` (FILE is a JSON object of its public_key_hex and seat, and nothing else)",
        crate::duty::fleetd_word())
}

/// Whether this front keeps the public half of `seat`'s key, made on another machine, under the key directory `key_dir`.
pub(crate) fn half_kept(key_dir: &Path, seat: &str) -> Result<bool, String> {
    stands(&key_dir.join(HALF_DIR).join(format!("{seat}.json")))
}

/// Where a catalog seat's key is.
enum Custody {
    /// Its file stands in the key directory, whatever it holds.
    Here,
    /// On another machine or in an isolated OS principal's private home, and its public half is kept here.
    Half,
    /// On this other node, which the seat's record names, and this front has neither the key nor its half.
    Node(String),
    /// Enrolled in `seats.isolated_seats`: its private key lives in the OS principal's private home
    /// (0600 in 0700), never minted in the daemon key directory, and its public half is not kept yet.
    Isolated,
    /// Nowhere yet: this front's box makes it.
    Unmade,
}

/// What one seat's pass came to, and its line.
enum Outcome {
    Held(String),
    /// Held, and its key's grants differ from what its roles give ([`Check::regrant`]): its lines, whether they grant (or
    /// would grant) what the roles add, and whether they name what the key holds beyond them.
    Regranted { lines: String, granted: bool, beyond: bool },
    /// Enrolled, or would be.
    Done(String),
    /// Its key is another node's to make, and its public half has not been brought.
    Owed(String),
}

/// One run of the check over an estate the caller selected.
pub struct Check<'a> {
    pub front: &'a mut dyn Front,
    /// The front's administrator key file, which asks the catalog and signs every identity.add.
    pub admin_key: PathBuf,
    /// `<fleet home>/_global`: the settings' and the key directory's base, and registry.json's home.
    pub global_dir: PathBuf,
    /// `<fab home>/_global`, where registry-authored.json (the authored teams a lead is proved by) lives.
    pub fab_global: PathBuf,
    /// A fleet setting as the resident folds it.
    pub setting: &'a dyn Fn(&str) -> Value,
    /// The other node a seat's record names, None when it names this box or none ([`recorded_node`]).
    pub node: &'a dyn Fn(&str) -> Result<Option<String>, String>,
    /// The role a seat's record names and which of its rights were given with it, None when it names none
    /// ([`recorded_role_rights`]).
    pub role: &'a dyn Fn(&str) -> Result<Option<Role>, String>,
    /// `seats.move_front_ready_s`'s catalog bounds.
    pub ready_bounds: (f64, f64),
    /// The front's socket, for the stamp (absent when the caller names none).
    pub sock: Option<PathBuf>,
    pub release: String,
    /// Write (`--apply`), or only say what it would do.
    pub apply: bool,
    /// The clock the stamp's age is measured against (unix seconds).
    pub now: f64,
}

impl Check<'_> {
    /// The pass: one line per seat it acts on, would act on or is refused for, then the count. Err when the catalog does
    /// not answer, which the timer reads as exit 1.
    pub fn run(&mut self, out: &mut dyn std::io::Write) -> Result<(), String> {
        let names = self.catalog(&self.budget()?)?;
        let inputs = self.stamp_inputs(&names);
        let now_stamp = crate::enrolstamp::stamp(&inputs);
        let record = crate::enrolstamp::StampRecord::read(&crate::enrolstamp::stamp_path(&self.global_dir));
        let bound = crate::enrolstamp::full_pass_seconds(&|k| (self.setting)(k));
        let now = self.now;
        if self.apply && crate::enrolstamp::may_skip(record.as_ref(), &now_stamp, now, bound) {
            let since = record.as_ref().map(|r| r.at).unwrap_or(0.0);
            let dir = self.key_dir()?;
            let owed: Vec<&str> = names.iter().filter(|seat| matches!(self.custody(&dir, seat), Ok(Custody::Node(_) | Custody::Isolated))).map(String::as_str).collect();
            let _ = writeln!(out, "seat keys: {} catalog seats, unchanged since {} ({:.0}s of {:.0}s); no seat asked{}",
                names.len(), crate::enrolstamp::stamp_line(since), now - since, bound, owed_count(&owed));
            return Ok(());
        }
        let (mut held, mut done, mut owed, mut refused) = (0, 0, Vec::new(), Vec::new());
        let (mut granted, mut beyond) = (0, 0);
        for seat in &names {
            match self.budget().and_then(|budget| self.ensure(seat, &names, &budget)) {
                Ok(Outcome::Held(_)) => held += 1,
                Ok(Outcome::Regranted { lines, granted: g, beyond: b }) => {
                    held += 1;
                    granted += usize::from(g);
                    beyond += usize::from(b);
                    let _ = writeln!(out, "{lines}");
                }
                Ok(Outcome::Done(line)) => {
                    done += 1;
                    let _ = writeln!(out, "{line}");
                }
                Ok(Outcome::Owed(line)) => {
                    let _ = writeln!(out, "{line}");
                    owed.push(seat.as_str());
                }
                Err(why) => {
                    let _ = writeln!(out, "REFUSED {seat}: {why}");
                    refused.push(seat.as_str());
                }
            }
        }
        if self.apply && refused.is_empty() {
            let stamp = crate::enrolstamp::stamp(&self.stamp_inputs(&names));
            let _ = crate::enrolstamp::StampRecord { stamp, at: now }
                .write(&crate::enrolstamp::stamp_path(&self.global_dir));
        }
        let named = if refused.is_empty() { String::new() } else { format!(" ({})", refused.join(", ")) };
        let verb = if self.apply { "enrolled" } else { "would enrol" };
        let mut moved = String::new();
        if granted > 0 {
            moved.push_str(&format!(", {granted} {}", if self.apply { "granted their roles' capabilities" } else { "would be granted their roles' capabilities" }));
        }
        if beyond > 0 {
            moved.push_str(&format!(", {beyond} holding more than their roles give"));
        }
        let _ = writeln!(out, "seat keys: {} catalog seats, {held} held, {done} {verb}, {} refused{named}{}{moved}", names.len(), refused.len(), owed_count(&owed));
        Ok(())
    }

    pub fn run_one(&mut self, seat: &str, out: &mut dyn std::io::Write) -> Result<(), String> {
        validate_seat(seat)?;
        let budget = self.budget()?;
        let names = self.catalog(&budget)?;
        let (Outcome::Held(line) | Outcome::Done(line) | Outcome::Owed(line) | Outcome::Regranted { lines: line, .. }) = self.ensure(seat, &names, &budget)?;
        let _ = writeln!(out, "{line}");
        Ok(())
    }

    fn stamp_inputs(&self, names: &[String]) -> crate::enrolstamp::Inputs {
        let key_dir = (self.setting)("seats.key_dir").as_str().filter(|d| !d.is_empty())
            .map(|d| self.global_dir.join(d)).unwrap_or_else(|| self.global_dir.join("keys"));
        crate::enrolstamp::Inputs {
            release: self.release.clone(),
            socket: self.sock.as_ref().map(|s| crate::enrolstamp::socket_field(s)).unwrap_or_default(),
            names: names.to_vec(),
            key_dir: key_dir.display().to_string(),
            files: names.iter().map(|seat| {
                if validate_seat(seat).is_err() {
                    return format!("{seat}:invalid");
                }
                let key = key_dir.join(format!("{seat}.json"));
                let half = key.with_file_name(HALF_DIR).join(format!("{seat}.json"));
                let node = match self.custody(&key_dir, seat) {
                    Ok(Custody::Node(node)) => format!("|node={node}"),
                    Ok(Custody::Isolated) => "|isolated".to_owned(),
                    _ => String::new(),
                };
                // What the seat's roles give is an input too, so a role change (its record, the team, seats.integrator_seat,
                // seats.role_grants) runs the pass whole and reaches a key that is already enrolled.
                let owed = match self.plan(seat) {
                    Ok(plan) => format!("|roles={}|caps={}|lead={}", plan.named(), plan.caps.join(","), plan.lead_of.unwrap_or_default()),
                    Err(_) => "|roles=unread".to_owned(),
                };
                format!("{seat}:{}|{}{node}{owed}", crate::enrolstamp::stat_field(&key), crate::enrolstamp::stat_field(&half))
            }).collect(),
        }
    }

    fn budget(&self) -> Result<Budget, String> {
        Budget::new(&(self.setting)(READY_SETTING), self.ready_bounds)
    }

    fn catalog(&mut self, budget: &Budget) -> Result<Vec<String>, String> {
        let asked = json!({"op": "cli.run", "words": ["seat", "catalog", "--json"]});
        let reply = self.front.call(&self.admin_key, asked, budget.call_timeout());
        let unanswered = || "the front's canonical seat catalog did not answer; nothing enrolled".to_owned();
        let reply = reply.map_err(|why| format!("the front's canonical seat catalog did not answer ({why}); nothing enrolled"))?;
        if reply["ok"] != json!(true) || reply["data"]["rc"] != json!(0) {
            let why = reply["error"].as_str().unwrap_or("cli.run refused");
            return Err(format!("the front refused its seat catalog: {why}"));
        }
        let lines: Vec<&str> = reply["data"]["lines"].as_array().ok_or_else(unanswered)?.iter().filter_map(Value::as_str).collect();
        let doc: Value = serde_json::from_str(&lines.join("\n")).map_err(|_| unanswered())?;
        let mut names: Vec<String> = Vec::new();
        for row in doc["families"].as_array().ok_or_else(unanswered)? {
            for name in row["seats"].as_array().ok_or_else(unanswered)? {
                let name = name.as_str().ok_or_else(unanswered)?;
                if !names.iter().any(|n| n == name) {
                    names.push(name.to_owned());
                }
            }
        }
        if budget.late() {
            return Err("the front's canonical seat catalog answered after the enrollment budget; nothing enrolled".into());
        }
        Ok(names)
    }

    pub fn run_public_half(&mut self, seat: &str, half_path: &Path, out: &mut dyn std::io::Write) -> Result<(), String> {
        validate_seat(seat)?;
        let key_dir = self.key_dir()?;
        let key = key_dir.join(format!("{seat}.json"));
        let kept = key_dir.join(HALF_DIR).join(format!("{seat}.json"));
        if stands(&key)? {
            return Err(format!(
                "{seat} has a key file on this machine: a seat has one key, and a public half is for a key that lives elsewhere"
            ));
        }
        let public = read_half(half_path, seat)?;
        let mark = half_mark(&public);
        let made = !stands(&kept)?;
        if !made && read_half(&kept, seat)? != public {
            let kept_name = kept.file_name().map(|n| n.to_string_lossy()).unwrap_or_default();
            return Err(format!(
                "this front already keeps another public half for {seat} ({kept_name}); it was not replaced"
            ));
        }
        let budget = self.budget()?;
        let names = self.catalog(&budget)?;
        let plan = self.plan(seat)?;
        let role = plan.role;
        let recorded = names.iter().any(|n| n == seat);
        if !self.apply {
            if recorded {
                let _ = writeln!(
                    out,
                    "WOULD ENROL {seat}'s public half ({mark}) as {role} through identity.add with {}; writes nothing",
                    plan.owed().join(", ")
                );
            } else {
                let _ = writeln!(
                    out,
                    "WOULD KEEP {seat}'s public half ({mark}): the front's seat catalog does not name it yet; writes nothing"
                );
            }
            return Ok(());
        }
        if made {
            keep_half(&kept, seat, &public)?;
        }
        if !recorded {
            let _ = writeln!(
                out,
                "KEPT {seat}'s public half ({mark}): no key is minted for that name here. The front's seat catalog does not name it yet: record it with fleet seat add, then run this again to enrol it"
            );
            return Ok(());
        }
        let add_req = json!({
            "op": "identity.add",
            "kind": "seat",
            "name": seat,
            "public_key": public,
            "role": role,
            "capabilities": plan.caps,
        });
        let data = match self.add_checked(add_req.clone(), &budget) {
            Ok(data) => data,
            Err((why, refused)) => {
                if made && refused {
                    let _ = std::fs::remove_file(&kept);
                }
                return Err(format!("the front would not enroll {seat}'s public half: {why}"));
            }
        };
        if is_unchanged(&data) {
            self.grant_scoped(seat, &public, &plan, &budget)?;
            let _ = writeln!(out, "ENROLLED already: {seat}'s public half ({mark}); existing grants preserved");
            return Ok(());
        }
        match self.add_checked(add_req, &budget) {
            Ok(again) if is_unchanged(&again) => {
                self.grant_scoped(seat, &public, &plan, &budget)?;
                let _ = writeln!(
                    out,
                    "ENROLLED {seat}'s public half ({mark}) as {role}; the front holds that name with that key, and its private half was never here"
                );
                Ok(())
            }
            Ok(_) => Err(format!(
                "the add answered ok, and the front then did not attest {seat} with that key (no `unchanged` answer); its half is kept, run this again"
            )),
            Err((why, _)) => Err(format!(
                "the add answered ok, and the front then did not attest {seat} with that key ({why}); its half is kept, run this again"
            )),
        }
    }

    fn key_dir(&self) -> Result<PathBuf, String> {
        key_dir_at(&self.global_dir, self.setting)
    }

    fn custody(&self, key_dir: &Path, seat: &str) -> Result<Custody, String> {
        custody_at(key_dir, seat, || is_isolated_seat(self.setting, seat), || (self.node)(seat))
    }

    fn ensure(&mut self, seat: &str, names: &[String], budget: &Budget) -> Result<Outcome, String> {
        validate_seat(seat)?;
        if !names.iter().any(|n| n == seat) {
            return Err(format!("{seat} is not in the front's canonical seat catalog; record it with fleet seat add first"));
        }
        let key_dir = self.key_dir()?;
        let key = key_dir.join(format!("{seat}.json"));
        let minted = match self.custody(&key_dir, seat).map_err(|why| format!("{why}; nothing was minted"))? {
            Custody::Half => return Ok(Outcome::Held(format!("KEY ELSEWHERE: {seat}'s key lives on another machine or isolated home and its public half is kept here; \
                nothing minted (--enrol-only --public-half FILE enrols it)"))),
            Custody::Node(node) => return Ok(Outcome::Owed(format!("KEY OWED: {seat}'s record puts it on node {node}, so its key is made there and nothing \
                was minted here; enrol that key's public half with {}", half_command(seat)))),
            Custody::Isolated => return Ok(Outcome::Owed(format!("KEY OWED: {seat} is enrolled in seats.isolated_seats, so its private key is minted in its own OS user's private home (0600 in 0700), never in the daemon key dir; enrol its public half with {}", half_command(seat)))),
            Custody::Here => false,
            Custody::Unmade => true,
        };
        let plan = self.plan(seat)?;
        let role = plan.role;
        if minted {
            if !self.apply {
                return Ok(Outcome::Done(format!("WOULD MINT {seat}'s own key and ENROL it as {role} through identity.add with {}; writes nothing",
                    plan.owed().join(", "))));
            }
            mint_own_key(&key)?;
        }
        let public = check_private(&key, "seat key").ok().and_then(|()| SeatKey::load(&key).ok())
            .filter(|k| SeatKey::verify(k.public_hex(), &k.sign(b"keycheck"), b"keycheck"))
            .map(|k| k.public_hex().to_owned())
            .ok_or_else(|| format!("{seat}'s key file is not a private, consistent seat key; it was not replaced, and nothing was enrolled"))?;
        match self.await_key(seat, &key, budget) {
            ("held", _) => return self.regrant(seat, &public, &plan, budget),
            ("absent", _) => {}
            (state, why) => return Err(format!("the seat's key was {state}: {why}")),
        }
        if !self.apply {
            return Ok(Outcome::Done(format!("WOULD ENROL {seat} as {role} through identity.add with {}; writes nothing", plan.owed().join(", "))));
        }
        let add = json!({"op": "identity.add", "kind": "seat", "name": seat, "public_key": public, "role": role, "capabilities": plan.caps});
        self.add(add, budget).map_err(|why| format!("the front would not enroll {seat}: {why}"))?;
        match self.await_key(seat, &key, budget) {
            ("held", _) => {}
            (state, why) => {
                return Err(format!("the front would not enroll {seat}: the add answered ok, and then the seat's key was {state}: {why}"))
            }
        }
        self.grant_scoped(seat, &public, &plan, budget)?;
        let with = if minted { " with a key minted for it" } else { "" };
        let not_given = plan.not_given(seat, &[]).map(|line| format!("\n{line}")).unwrap_or_default();
        Ok(Outcome::Done(format!("ENROLLED {seat} as {role}{with}; its own key proved session.whoami; no runtime files changed{not_given}")))
    }

    fn await_key(&mut self, seat: &str, key: &Path, budget: &Budget) -> (&'static str, String) {
        loop {
            let (state, why) = self.key_answer(seat, key, budget);
            if state != "wait" || budget.left().is_zero() {
                return (state, why);
            }
            budget.pause();
        }
    }

    fn key_answer(&mut self, seat: &str, key: &Path, budget: &Budget) -> (&'static str, String) {
        let timeout = budget.call_timeout().min(ADOPT_TIMEOUT);
        if timeout.is_zero() {
            return ("wait", budget.spent());
        }
        let reply = match self.front.call(key, json!({"op": "session.whoami"}), timeout) {
            Ok(reply) => reply,
            Err(why) => return ("wait", why),
        };
        if budget.late() {
            return ("wait", format!("it answered after the {} s budget ({READY_SETTING}) was spent", budget.seconds));
        }
        if reply["ok"] == json!(true) {
            let data = &reply["data"];
            if data["name"] == json!(seat) && data["seat"].as_str().is_some_and(|s| !s.is_empty()) {
                return ("held", String::new());
            }
            let said = |v: &Value| v.as_str().map(|s| format!("'{s}'")).unwrap_or_else(|| if v.is_null() { "None".into() } else { v.to_string() });
            return ("refused", format!("the key is held, but attested as name {}, seat {}, not this seat", said(&data["name"]), said(&data["seat"])));
        }
        match reply["error"].as_str() {
            Some("authentication_required") => ("absent", String::new()),
            Some(e @ ("authentication_failed" | "identity_snapshot_unconfirmed" | "identity_snapshot_stale" | "op_not_native" | "hook_unavailable")) => ("wait", format!("the identity view is undecided ({e})")),
            Some(e) => ("refused", format!("it answered {e}")),
            None => ("refused", format!("it answered {reply}")),
        }
    }

    fn add(&mut self, request: Value, budget: &Budget) -> Result<Value, String> {
        self.add_checked(request, budget).map_err(|(why, _)| why)
    }

    /// Like [`Self::add`], returning `(why, refused)` on error where `refused` is true when the front answered with an
    /// explicit refusal (vs a transport or budget timeout).
    fn add_checked(&mut self, request: Value, budget: &Budget) -> Result<Value, (String, bool)> {
        let mut why = budget.spent();
        loop {
            let timeout = budget.call_timeout();
            if timeout.is_zero() {
                return Err((why, false));
            }
            match self.front.call(&self.admin_key, request.clone(), timeout) {
                Ok(_) if budget.late() => why = format!("identity.add answered after the {} s budget ({READY_SETTING}) was spent", budget.seconds),
                Ok(reply) if reply["ok"] == json!(true) => return Ok(reply["data"].clone()),
                Ok(reply) => {
                    let msg = format!(
                        "identity.add answered {}",
                        reply["error"].as_str().map(str::to_owned).unwrap_or_else(|| reply.to_string())
                    );
                    return Err((msg, true));
                }
                Err(e) => why = e,
            }
            budget.pause();
        }
    }

    fn plan(&self, seat: &str) -> Result<Plan, String> {
        let named = name_grants(self.setting, &self.global_dir, &self.fab_global, seat)?;
        plan_of(named, (self.role)(seat)?, &(self.setting)(ROLE_GRANTS))
    }

    /// A held key against what it is owed ([`plan_of`]): the re-derive a role change needs, the census without `--apply`.
    /// What it is owed and lacks is granted through `fleet seat grant` (a lead's `settings.scoped_set` through
    /// identity.grant). What its role would bring and nobody gave is never granted here, and named when nobody has decided
    /// about it. What the key holds beyond its roles is named and left granted: only `fleet seat set --drop-right` takes one
    /// right, and `fleetc identity-revoke` ends a key. A key holding exactly its set is only held.
    fn regrant(&mut self, seat: &str, public: &str, plan: &Plan, budget: &Budget) -> Result<Outcome, String> {
        let words = |v: &Value| -> Vec<String> { v.as_array().into_iter().flatten().filter_map(Value::as_str).map(str::to_owned).collect() };
        let preview = self.seat_grant(seat, &plan.caps, true, budget)?;
        let (held, missing) = (words(&preview["held"]), words(&preview["added"]));
        let scoped_owed = plan.lead_of.is_some() && !held.iter().any(|c| c == SCOPED_SET);
        let beyond: Vec<&str> = held.iter().map(String::as_str)
            .filter(|c| !plan.caps.iter().chain(&plan.withheld).any(|o| o == c) && !(plan.lead_of.is_some() && *c == SCOPED_SET)).collect();
        let named = plan.named();
        let mut lines = Vec::new();
        let granted = !missing.is_empty() || scoped_owed;
        if granted {
            let owed: Vec<&str> = missing.iter().map(String::as_str).chain(scoped_owed.then_some(SCOPED_SET)).collect();
            if self.apply {
                if !missing.is_empty() {
                    self.seat_grant(seat, &missing, false, budget)?;
                }
                self.grant_scoped(seat, public, plan, budget)?;
                lines.push(format!("GRANTED {seat} ({named}) {}: its roles give them; every grant its key held stands", owed.join(", ")));
            } else {
                lines.push(format!("WOULD GRANT {seat} ({named}) {}: its roles give them and its enrolled key lacks them; writes nothing", owed.join(", ")));
            }
        }
        if !beyond.is_empty() {
            lines.push(format!("BEYOND ROLE {seat} ({named}) holds {} that its roles do not give; left as granted (`fleet seat set {seat} --drop-right RIGHT --why TEXT` takes one, `fleetc identity-revoke --name {seat}` ends the key)",
                beyond.join(", ")));
        }
        lines.extend(plan.not_given(seat, &held));
        if lines.is_empty() {
            return Ok(Outcome::Held(format!("ENROLLED already: {seat}; it holds what its roles ({named}) give, and its runtime files are as they were")));
        }
        Ok(Outcome::Regranted { lines: lines.join("\n"), granted, beyond: !beyond.is_empty() })
    }

    /// `fleet seat grant <seat> <caps> --json` asked of the front with the administrator (identity.promote: it adds what the
    /// key lacks, writes nothing it holds, and `--dry-run` only reads the plan): the plan or receipt it answers.
    fn seat_grant(&mut self, seat: &str, caps: &[String], dry_run: bool, budget: &Budget) -> Result<Value, String> {
        let joined = caps.join(",");
        let mut words = vec!["seat", "grant", seat, joined.as_str(), "--json"];
        if dry_run {
            words.push("--dry-run");
        }
        let reply = self.front.call(&self.admin_key, json!({"op": "cli.run", "words": words}), budget.call_timeout())
            .map_err(|why| format!("fleet seat grant {seat} did not answer ({why})"))?;
        let lines: Vec<&str> = reply["data"]["lines"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
        if reply["ok"] != json!(true) || reply["data"]["rc"] != json!(0) {
            let why = reply["error"].as_str().map(str::to_owned).unwrap_or_else(|| lines.join(" "));
            return Err(format!("fleet seat grant {seat} was refused: {why}"));
        }
        // An apply that found nothing to add answers the one unchanged line, not JSON.
        Ok(serde_json::from_str(&lines.join("\n")).unwrap_or(Value::Null))
    }

    /// A lead's `settings.scoped_set` for the project its authored team proves, through identity.grant (identity.add refuses
    /// it): asked again it answers unchanged. Nothing when the plan proves no lead.
    fn grant_scoped(&mut self, seat: &str, public: &str, plan: &Plan, budget: &Budget) -> Result<(), String> {
        let Some(project) = &plan.lead_of else { return Ok(()) };
        let key = format!("seat-keys:{seat}:{}:{project}", public.get(..16).unwrap_or(public));
        let ask = json!({"op": "identity.grant", "name": seat, "public_key": public, "capabilities": [SCOPED_SET], "project": project, "key": key});
        self.add_checked(ask, budget).map(|_| ())
            .map_err(|(why, _)| format!("the front would not grant {seat} {SCOPED_SET} as an authored member of {project}: {why}"))
    }
}

/// What a seat's NAME earns its key, whatever its record's role word says: the enrolment role (`integrator` for the seat
/// `seats.integrator_seat` names, else `seat`) with its declared verbs and that role's `seats.move_*_grants` additions, and
/// the authored project whose team proves it a lead (or member, under `seats.project_member_scoped_settings`), whose
/// `settings.scoped_set` only identity.grant gives. The seat-key check owes a key these ([`Check::plan`]); `fleet seat
/// rename` reads them for both names, since a seat moved onto a name that earns more is given more at the next pass.
pub fn name_grants(setting: &dyn Fn(&str) -> Value, global_dir: &Path, fab_global: &Path, seat: &str) -> Result<NameGrants, String> {
    let (role, key) = if setting("seats.integrator_seat").as_str() == Some(seat) {
        ("integrator", "seats.move_integrator_grants")
    } else {
        ("seat", "seats.move_seat_grants")
    };
    let extra = setting(key);
    let extra: Vec<&str> = extra.as_array().and_then(|a| a.iter().map(|g| g.as_str().filter(|g| !g.is_empty() && !g.contains(','))).collect())
        .ok_or_else(|| format!("{key} isn't a list of capabilities: {extra}"))?;
    let mut caps: Vec<String> = Vec::new();
    for cap in role_capabilities(role).map_err(|e| e.to_string())?.into_iter().chain(extra) {
        if !caps.iter().any(|c| c == cap) {
            caps.push(cap.to_owned());
        }
    }
    let members = setting("seats.project_member_scoped_settings") == json!(true);
    let want = seat.to_lowercase();
    let lead_of = crate::duty::authored_teams(global_dir, fab_global)?.into_iter().find(|(_, team)| team.iter().any(|m| {
        m["seat"].as_str().is_some_and(|s| s.to_lowercase() == want) && (members || m["role"] == json!("lead"))
    })).map(|(project, _)| project);
    Ok(NameGrants { role, caps, lead_of })
}

/// What a seat's name earns its key ([`name_grants`]).
pub struct NameGrants {
    /// The enrolment role identity.add records: `integrator` or `seat`.
    pub role: &'static str,
    /// That role's declared verbs and its `seats.move_*_grants` additions, in order, each once.
    pub caps: Vec<String>,
    /// The authored project that proves it a lead (or member), whose `settings.scoped_set` identity.grant gives.
    pub lead_of: Option<String>,
}

impl NameGrants {
    /// Everything the name earns: [`NameGrants::caps`], then `settings.scoped_set` when a team proves it a lead.
    pub fn earned(&self) -> Vec<&str> {
        self.caps.iter().map(String::as_str).chain(self.lead_of.is_some().then_some(SCOPED_SET)).collect()
    }
}

/// What a seat's key is owed ([`Check::plan`]).
struct Plan {
    /// The enrolment role identity.add records: `integrator` or `seat`.
    role: &'static str,
    /// The role words its capabilities come from: the enrolment role, then its record's.
    roles: Vec<String>,
    /// Every capability those give that identity.add and `fleet seat grant` may give, in order, each once.
    caps: Vec<String>,
    /// What its record's role would bring and nobody gave with it ([`ROLE_RIGHTS`]): never granted by the pass.
    withheld: Vec<String>,
    /// Whether its record says which rights were given with its role.
    decided: bool,
    /// The authored project that proves it a lead (or member), whose `settings.scoped_set` identity.grant gives.
    lead_of: Option<String>,
}

/// A name earns its base through [`name_grants`]. Only the record's role can add [`ROLE_RIGHTS`],
/// even when the record and the enrolment role use the same word.
fn plan_of(named: NameGrants, role: Option<Role>, words: &Value) -> Result<Plan, String> {
    // Validate the whole map even when no record role matches.
    let gives = role_grants(Some(words), role.as_ref().map_or("", |r| r.word.as_str())).map_err(|e| e.to_string())?;
    let (mut caps, mut withheld) = (named.caps, Vec::new());
    let mut roles = vec![named.role.to_owned()];
    let mut decided = true;
    if let Some(role) = role {
        for cap in gives {
            if caps.iter().any(|c| c == cap) { continue; }
            let given = role.rights.as_ref().is_some_and(|r| r.iter().any(|c| c == cap));
            if given { &mut caps } else { &mut withheld }.push(cap.to_owned());
        }
        decided = role.rights.is_some();
        if role.word != named.role { roles.push(role.word); }
    }
    Ok(Plan { role: named.role, roles, caps, withheld, decided, lead_of: named.lead_of })
}

/// The rights `seat`'s key has by its name, whatever its record's role: the pass gives each back, so none is taken alone.
pub(crate) fn name_rights(setting: &dyn Fn(&str) -> Value, global_dir: &Path, fab_global: &Path, seat: &str) -> Result<Vec<String>, String> {
    let plan = plan_of(name_grants(setting, global_dir, fab_global, seat)?, None, &setting(ROLE_GRANTS))?;
    Ok(plan.owed().into_iter().map(str::to_owned).collect())
}

impl Plan {
    fn named(&self) -> String {
        self.roles.join(", ")
    }

    /// The line naming what its role would bring that nobody gave and `held` lacks, with the command that gives it.
    fn not_given(&self, seat: &str, held: &[String]) -> Option<String> {
        if self.decided { return None; }
        let lacks: Vec<&str> = self.withheld.iter().filter(|c| !held.contains(c)).map(String::as_str).collect();
        let word = self.roles.last().filter(|_| !lacks.is_empty())?;
        Some(format!("NOT GIVEN {seat} ({}) {}: its role would bring them and nobody gave them with it; {} gives them",
            self.named(), lacks.join(", "), with_rights_command(seat, word)))
    }

    /// Everything it is owed, for a line: [`Plan::caps`], then `settings.scoped_set` when a team proves it a lead.
    fn owed(&self) -> Vec<&str> {
        self.caps.iter().map(String::as_str).chain(self.lead_of.is_some().then_some(SCOPED_SET)).collect()
    }
}

/// The seat key directory `seats.key_dir` names under `global_dir` (an absolute one stands as it is).
fn key_dir_at(global_dir: &Path, setting: &dyn Fn(&str) -> Value) -> Result<PathBuf, String> {
    match setting("seats.key_dir").as_str().filter(|d| !d.is_empty()) {
        Some(dir) => Ok(global_dir.join(dir)),
        None => Err("seats.key_dir names no seat key directory".into()),
    }
}

/// A key file under `seat`'s name (or a case-variant of it) that belongs to another name: a second hard link at
/// `<seat>.json` or `<global>/seats/<seat>/<agentmint.key_file>`, or any case-variant key file (`<Other>.json` or
/// `<global>/seats/<Other>/<agentmint.key_file>`) on a case-sensitive filesystem, which collides with `seat` in
/// case-insensitive chat and settings. Only names and link counts are read; invalid settings or unreadable directories
/// fail closed (`Err`).
pub(crate) fn shared_key(global_dir: &Path, setting: &dyn Fn(&str) -> Value, seat: &str) -> Result<Option<PathBuf>, String> {
    use std::os::unix::fs::MetadataExt;
    let is_shared = |path: &Path| -> Result<bool, String> {
        match std::fs::symlink_metadata(path) {
            Ok(m) => Ok(m.is_file() && m.nlink() > 1),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(format!("{} cannot be read ({e})", path.display())),
        }
    };
    let check_json_dir = |dir: &Path| -> Result<Option<PathBuf>, String> {
        let exact = dir.join(format!("{seat}.json"));
        if is_shared(&exact)? {
            return Ok(Some(exact));
        }
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(format!("{} cannot be read ({e})", dir.display())),
        };
        for entry in entries {
            let entry = entry.map_err(|e| format!("{} cannot be read ({e})", dir.display()))?;
            let name = entry.file_name();
            let Some(stem) = name.to_str().and_then(|s| s.strip_suffix(".json")) else { continue };
            if stem != seat && stem.eq_ignore_ascii_case(seat) {
                return Ok(Some(entry.path()));
            }
        }
        Ok(None)
    };
    match setting("seats.key_dir") {
        Value::String(s) if s.is_empty() => {}
        _ => {
            let dir = key_dir_at(global_dir, setting)?;
            if let Some(hit) = check_json_dir(&dir)? {
                return Ok(Some(hit));
            }
            if let Some(hit) = check_json_dir(&dir.join("public"))? {
                return Ok(Some(hit));
            }
        }
    }
    let agent_leaf_val = setting("agentmint.key_file");
    let agent_leaf = agent_leaf_val
        .as_str()
        .ok_or_else(|| "agentmint.key_file is not a filename".to_owned())?;
    let agent_key = crate::agentmint::key_path_at(global_dir, seat, agent_leaf)?;
    if is_shared(&agent_key)? {
        return Ok(Some(agent_key));
    }
    let seats_dir = global_dir.join("seats");
    match std::fs::read_dir(&seats_dir) {
        Ok(entries) => {
            for entry in entries {
                let entry = entry.map_err(|e| format!("{} cannot be read ({e})", seats_dir.display()))?;
                let name = entry.file_name();
                let Some(other) = name.to_str() else { continue };
                if other != seat && other.eq_ignore_ascii_case(seat) {
                    let candidate = entry.path().join(agent_leaf);
                    match std::fs::symlink_metadata(&candidate) {
                        Ok(_) => return Ok(Some(candidate)),
                        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                        Err(e) => return Err(format!("{} cannot be read ({e})", candidate.display())),
                    }
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{} cannot be read ({e})", seats_dir.display())),
    }
    Ok(None)
}

fn is_isolated_seat(setting: &dyn Fn(&str) -> Value, seat: &str) -> Result<bool, String> {
    let mut map = Map::new();
    map.insert(
        fleetd_infra::os_user::ISOLATED_SEATS_KEY.into(),
        setting(fleetd_infra::os_user::ISOLATED_SEATS_KEY),
    );
    let policy = fleetd_infra::os_user::IsolationPolicy::from_settings_map(&map)?;
    Ok(policy.is_isolated(seat))
}

/// Where `seat`'s key is, by isolation enrollment, its files in `key_dir`, and then the other node `node` reads from
/// its record. What cannot be read is an error, never "not there".
fn custody_at(
    key_dir: &Path,
    seat: &str,
    isolated: impl FnOnce() -> Result<bool, String>,
    node: impl FnOnce() -> Result<Option<String>, String>,
) -> Result<Custody, String> {
    if isolated()? {
        if half_kept(key_dir, seat)? {
            return Ok(Custody::Half);
        }
        return Ok(Custody::Isolated);
    }
    if stands(&key_dir.join(format!("{seat}.json")))? {
        return Ok(Custody::Here);
    }
    if half_kept(key_dir, seat)? {
        return Ok(Custody::Half);
    }
    Ok(node()?.map_or(Custody::Unmade, Custody::Node))
}

/// What the seat_keys pass the client runs right after `fleet seat add` (`--seat SEAT --enrol-only --apply`, [`Check::run_one`])
/// would do for the seat `record` is about to record, read from the same custody that pass reads; one line for the add's plan.
/// Nothing is read but names: no key file is opened.
pub(crate) fn add_plan(global_dir: &Path, setting: &dyn Fn(&str) -> Value, proc_root: &Path, seat: &str, record: &Map<String, Value>) -> String {
    let custody = key_dir_at(global_dir, setting)
        .and_then(|dir| custody_at(&dir, seat, || is_isolated_seat(setting, seat), || other_node(seat, record, setting, proc_root)).map(|custody| (dir, custody)));
    match custody {
        Ok((dir, Custody::Here)) => format!("signing key: already held at {}; nothing minted", dir.join(format!("{seat}.json")).display()),
        Ok((_, Custody::Half)) => "signing key: held on another machine or isolated home, whose public half is kept here; nothing minted".into(),
        Ok((_, Custody::Node(node))) => format!("signing key: made on node {node}, where its record puts it; nothing minted here (enrol its public half with {})", half_command(seat)),
        Ok((_, Custody::Isolated)) => format!("signing key: minted in {seat}'s isolated OS user's private home (never by daemon); enrol its public half with {}", half_command(seat)),
        Ok((_, Custody::Unmade)) => "signing key: minted after the add (seat_keys --enrol-only)".into(),
        Err(why) => format!("signing key: not known before the add ({why}); the seat_keys pass after the add decides"),
    }
}

pub(crate) fn ensure_local_seat_key(
    global_dir: &Path,
    state_root: &Path,
    settings: &Map<String, Value>,
    default_grants: Option<&[String]>,
    proc_root: &Path,
    seat: &str,
    record: &Map<String, Value>,
) -> Result<Option<PathBuf>, String> {
    use crate::identity::{deny_policy, flat_deny_read, identities_from_store};
    use crate::identity::store::{add, shared, Context, StoreError};

    validate_seat(seat)?;
    if matches!(settings.get("seats.key_dir"), Some(Value::String(s)) if s.is_empty()) {
        return Ok(None);
    }
    let get = |k: &str| settings.get(k).cloned().unwrap_or(Value::Null);
    let key_dir = key_dir_at(global_dir, &get)?;
    let key = key_dir.join(format!("{seat}.json"));
    let minted = match custody_at(&key_dir, seat, || is_isolated_seat(&get, seat), || other_node(seat, record, &get, proc_root))
        .map_err(|why| format!("{why}; nothing was minted"))?
    {
        Custody::Half => return Ok(None),
        Custody::Node(node) => {
            return Err(format!(
                "{seat}'s record puts it on node {node}, so its key is made there and nothing was minted here; enrol that key's public half with {}",
                half_command(seat)
            ));
        }
        Custody::Isolated => {
            return Err(format!(
                "{seat} is enrolled in seats.isolated_seats, so its private key is minted in its own OS user's private home (0600 in 0700), never by the daemon; enrol its public half with {}",
                half_command(seat)
            ));
        }
        Custody::Here => false,
        Custody::Unmade => true,
    };

    let fab_global = (global_dir.file_name().and_then(|n| n.to_str()) == Some("_global"))
        .then(|| global_dir.parent().and_then(Path::parent).map(|p| p.join(".fab/_global")))
        .flatten()
        .unwrap_or_else(|| global_dir.to_path_buf());
    let named = name_grants(&get, global_dir, &fab_global, seat)?;
    let plan = plan_of(named, role_of(record), &get(ROLE_GRANTS))?;

    // Verify admin key and identity store BEFORE minting a new key file on disk.
    let admin_path = state_root.join("admin-key.json");
    let admin_raw = fleetd_infra::fs::read_regular(&admin_path)
        .map_err(|e| format!("front admin key {} unreadable ({e}); {seat}'s key was not enrolled", admin_path.display()))?;
    let admin_doc: Value = fleetd_infra::json::decode(&admin_raw)
        .map_err(|e| format!("front admin key {} did not parse ({e}); {seat}'s key was not enrolled", admin_path.display()))?;
    let admin_public = admin_doc
        .get("public_key_hex")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| format!("front admin key {} names no public_key_hex; {seat}'s key was not enrolled", admin_path.display()))?
        .to_owned();
    let store = shared::at(state_root)
        .map_err(|e| format!("the identity store would not open ({}); {seat}'s key was not enrolled", e.text()))?;
    let limits = *store.limits();
    let deny = deny_policy(flat_deny_read(global_dir));

    if minted {
        mint_own_key(&key)?;
    }
    let public = check_private(&key, "seat key")
        .ok()
        .and_then(|()| SeatKey::load(&key).ok())
        .filter(|k| SeatKey::verify(k.public_hex(), &k.sign(b"keycheck"), b"keycheck"))
        .map(|k| k.public_hex().to_owned())
        .ok_or_else(|| format!("{seat}'s key file is not a private, consistent seat key; it was not replaced, and nothing was enrolled"))?;

    let mut req = Map::new();
    req.insert("kind".into(), json!("seat"));
    req.insert("name".into(), json!(seat));
    req.insert("public_key".into(), json!(public));
    req.insert("role".into(), json!(plan.role));
    req.insert("capabilities".into(), json!(plan.caps));

    store
        .write(|opened| {
            let identities = identities_from_store(opened, &deny)
                .map_err(|e| StoreError::new("STORAGE_IO", e.to_string()))?;
            if identities
                .get(&public)
                .is_some_and(|row| row.name.as_deref() == Some(seat) && row.seat_id.is_some())
            {
                return Ok(());
            }
            let admin_row = identities.get(&admin_public).ok_or_else(|| {
                StoreError::new(
                    "AUTH_DENIED",
                    format!("front admin key {} is not enrolled in the identity store", admin_path.display()),
                )
            })?;
            let missing = || StoreError::new("AUTH_DENIED", "front admin identity carries no principal, project and session");
            let admin_ctx = Context {
                principal_id: admin_row.principal_id.clone().ok_or_else(missing)?,
                project_id: admin_row.project_id.clone().ok_or_else(missing)?,
                repo_id: admin_row.repo_id.clone(),
                session_id: admin_row.session_id.clone().ok_or_else(missing)?,
                capabilities: admin_row.capabilities.iter().cloned().collect(),
                seat_id: admin_row.seat_id.clone(),
                incarnation_id: admin_row.incarnation_id.clone(),
                team_id: admin_row.team_id.clone(),
                name: admin_row.name.clone(),
                public_key_hex: Some(admin_public.clone()),
            };
            add::add(opened, &admin_ctx, &req, default_grants, &limits).map(|_| ())
        })
        .map_err(|e| format!("the front would not enroll {seat}'s seat key ({})", e.text()))?;

    Ok(Some(key))
}

/// Whether anything stands at `path`, a dangling link included. Only a path that is not there is false: one that cannot be looked
/// at may hold a key or a half.
fn stands(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{} cannot be read ({e})", path.display())),
    }
}

/// `, N owed (a, b)` for a pass's count, or nothing.
fn owed_count(owed: &[&str]) -> String {
    if owed.is_empty() { String::new() } else { format!(", {} owed ({})", owed.len(), owed.join(", ")) }
}

fn validate_seat(seat: &str) -> Result<(), String> {
    if seat.is_empty() || seat.contains('/') || seat.contains('\\') || seat.contains('\0') || seat == "." || seat == ".." {
        return Err(format!("unsafe seat name: '{seat}'"));
    }
    Ok(())
}

fn is_unchanged(data: &Value) -> bool {
    match data.get("unchanged") {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => !s.is_empty(),
        _ => false,
    }
}

fn half_mark(public: &str) -> String {
    let bytes = fleetd_infra::crypto::hex_decode_lower(public).unwrap_or_default();
    fleetd_infra::crypto::sha256_hex(&bytes)[..16].to_owned()
}

/// Read and validate a public-half JSON file (`{"public_key_hex": "...", "seat": "..."}` and nothing else).
/// Refuses symlinks, non-regular files, extra fields (such as a private `seed_hex`), mismatched seat names,
/// non-64-lowercase-hex keys, and off-curve/weak Ed25519 keys. Never prints file contents.
fn read_half(path: &Path, seat: &str) -> Result<String, String> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let raw = fleetd_infra::fs::read_regular(path)
        .map_err(|_| format!("{name} is not a readable public half"))?;
    let doc: Value = serde_json::from_slice(&raw)
        .map_err(|_| format!("{name} is not a readable public half"))?;
    let Some(obj) = doc.as_object() else {
        return Err(format!(
            "{name} is not a public half (exactly public_key_hex and seat): a whole key file never leaves its machine, and nothing of it was sent"
        ));
    };
    if obj.len() != 2 || !obj.contains_key("public_key_hex") || !obj.contains_key("seat") {
        return Err(format!(
            "{name} is not a public half (exactly public_key_hex and seat): a whole key file never leaves its machine, and nothing of it was sent"
        ));
    }
    if obj.get("seat").and_then(Value::as_str) != Some(seat) {
        return Err(format!("{name} is another seat's public half, not {seat}'s"));
    }
    let Some(public) = obj.get("public_key_hex").and_then(Value::as_str) else {
        return Err(format!("{name} names no public key (64 lowercase hex)"));
    };
    if public.len() != 64 || !public.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(format!("{name} names no public key (64 lowercase hex)"));
    }
    let key_bytes: [u8; 32] = fleetd_infra::crypto::hex_decode_lower(public)
        .and_then(|b| b.try_into().ok())
        .ok_or_else(|| format!("{name} names no public key (64 lowercase hex)"))?;
    if !fleetd_infra::crypto::valid_public_key(&key_bytes) {
        return Err(format!("{name} names no valid Ed25519 public key"));
    }
    Ok(public.to_owned())
}

/// Keep a remote seat's public half under `<seats.key_dir>/public/<seat>.json` (0700 dir, 0644 file),
/// placed atomically via temp file + hard link so an existing file or symlink is never replaced.
fn keep_half(path: &Path, seat: &str, public: &str) -> Result<(), String> {
    use fleetd_infra::crypto::{hex_encode, random_bytes};
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = path.parent().ok_or("a public half path names no directory")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let body = format!("{}\n", json!({"public_key_hex": public, "seat": seat}));
    let temp = dir.join(format!(".half-{}.json", hex_encode(&random_bytes::<6>().map_err(|e| format!("urandom: {e}"))?)));
    // fail-open-allow: a create-only write of a new public-half file (O_EXCL), never a read; any failure refuses the enrolment.
    let wrote = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o644).open(&temp)
        .and_then(|mut f| f.write_all(body.as_bytes()).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::hard_link(&temp, path));
    let _ = std::fs::remove_file(&temp);
    match wrote {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(format!(
            "this front already keeps a public half for {seat} ({}); it was not replaced",
            path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
        )),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

fn mint_own_key(path: &Path) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use fleetd_infra::crypto::{dregg_seed_key, ed25519_public_key, hex_encode, random_bytes, SDK_KEY_PATH};
    let dir = path.parent().ok_or("a key path names no directory")?;
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let master = random_bytes::<64>().map_err(|e| format!("urandom: {e}"))?;
    let public = hex_encode(&ed25519_public_key(&dregg_seed_key(&master, SDK_KEY_PATH)));
    let created = fleetd_infra::time::UtcTimestamp::now().map(|t| t.as_unix_f64()).ok_or("the clock did not read")?;
    let body = json!({"seed_hex": hex_encode(&master), "public_key_hex": public, "created_at": created}).to_string();
    let temp = dir.join(format!(".mint-{}.json", hex_encode(&random_bytes::<6>().map_err(|e| format!("urandom: {e}"))?)));
    // fail-open-allow: a create-only write of a new key file (O_EXCL), never a read; any failure refuses the mint.
    let wrote = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&temp)
        .and_then(|mut f| f.write_all(body.as_bytes()).and_then(|()| f.sync_all()))
        .and_then(|()| std::fs::hard_link(&temp, path));
    let _ = std::fs::remove_file(&temp);
    match wrote {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Err(format!(
            "{} appeared while this mint ran; it was not replaced, run the enrolment again",
            path.file_name().map(|n| n.to_string_lossy()).unwrap_or_default()
        )),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

#[cfg(test)]
mod hardening_w3_tests {
    use super::*;

    struct NoopFront;
    impl Front for NoopFront {
        fn call(&mut self, _key: &Path, _request: Value, _timeout: Duration) -> Result<Value, String> {
            Err("unused".into())
        }
    }

    #[test]
    fn budget_rejects_negative_and_overflow_seconds_without_panicking() {
        assert!(Budget::new(&json!(-1.0), (-5.0, 60.0)).is_err());
        assert!(Budget::new(&json!(1e300), (0.0, 1e300)).is_err());
    }

    #[test]
    fn stamp_inputs_rejects_path_traversal_seat_names() {
        let base = std::env::temp_dir().join(format!("fleetd-seats-w3-keycheck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        std::fs::create_dir_all(global.join("keys")).unwrap();
        let canary = base.join("canary.json");
        std::fs::write(&canary, b"canary").unwrap();
        let canary_stat = crate::enrolstamp::stat_field(&canary);
        assert_ne!(canary_stat, "missing");
        let mut front = NoopFront;
        let setting = |_: &str| json!("keys");
        let check = Check {
            front: &mut front,
            admin_key: base.join("admin.json"),
            global_dir: global,
            fab_global: base.join("fab"),
            setting: &setting,
            node: &|_| Ok(None),
            role: &|_| Ok(None),
            ready_bounds: (1.0, 60.0),
            sock: None,
            release: "rel".into(),
            apply: false,
            now: 1000.0,
        };
        let inputs = check.stamp_inputs(&["../../canary".to_owned()]);
        assert_eq!(inputs.files, vec!["../../canary:invalid".to_owned()]);
        assert!(!inputs.files[0].contains(&canary_stat));
        let _ = std::fs::remove_dir_all(&base);
    }

    struct FailingFront(&'static str);
    impl Front for FailingFront {
        fn call(&mut self, _key: &Path, _request: Value, _timeout: Duration) -> Result<Value, String> {
            Err(self.0.to_owned())
        }
    }

    fn check_with<'a>(front: &'a mut dyn Front) -> Check<'a> {
        let setting = |_: &str| json!("keys");
        Check {
            front,
            admin_key: std::env::temp_dir().join("no-such-admin.json"),
            global_dir: std::env::temp_dir(),
            fab_global: std::env::temp_dir(),
            setting: Box::leak(Box::new(setting)) as &'static dyn Fn(&str) -> Value,
            node: &|_| Ok(None),
            role: &|_| Ok(None),
            ready_bounds: (1.0, 60.0),
            sock: None,
            release: "rel".into(),
            apply: false,
            now: 1000.0,
        }
    }

    /// The catch-all "did not answer" hid `AF_UNIX path too long` behind a refusal that named nothing: a failed catalogue call must carry the front's own reason in the refusal.
    #[test]
    fn a_catalogue_call_that_fails_names_the_real_error() {
        let mut front = FailingFront("dial /tmp/x: AF_UNIX path too long");
        let mut check = check_with(&mut front);
        let budget = Budget::new(&json!(5.0), (1.0, 60.0)).expect("budget");
        let err = check.catalog(&budget).expect_err("a failed dial is no catalogue");
        assert!(err.contains("the front's canonical seat catalog did not answer"), "{err}");
        assert!(err.ends_with("; nothing enrolled"), "{err}");
        assert!(err.contains("dial /tmp/x: AF_UNIX path too long"), "the refusal must name the real error: {err}");
    }

    // danger: refusal: daemon seat_keys must never mint a daemon-owned 0600 key in `<global>/keys/` for a seat enrolled in `seats.isolated_seats`, because the isolated OS user cannot read daemon-owned 0600 files without forbidden permission widening.
    #[test]
    fn isolated_seat_is_never_minted_in_daemon_key_dir_and_enrols_public_half() {
        use fleetd_infra::crypto::{dregg_seed_key, ed25519_public_key, hex_encode, SDK_KEY_PATH};
        struct CatalogFront(std::collections::BTreeSet<String>);
        impl Front for CatalogFront {
            fn call(&mut self, _: &Path, req: Value, _: Duration) -> Result<Value, String> {
                match req["op"].as_str() {
                    Some("cli.run") => Ok(json!({"ok": true, "data": {"rc": 0, "lines": [json!({"families": [{"seats": ["seat-a"]}]}).to_string()]}})),
                    Some("identity.add") => Ok(json!({"ok": true, "data": {"unchanged": !self.0.insert(req["public_key"].as_str().unwrap_or("").to_owned())}})),
                    other => Err(format!("unexpected op {other:?}")),
                }
            }
        }
        let base = std::env::temp_dir().join(format!("fleetd-seats-iso-keycheck-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let global = base.join("global");
        std::fs::create_dir_all(global.join("keys")).unwrap();
        let setting = |k: &str| match k {
            "seats.key_dir" => json!("keys"),
            "seats.move_front_ready_s" => json!(5.0),
            "seats.move_seat_grants" => json!([]),
            "seats.isolated_seats" => json!(["seat-a"]),
            _ => Value::Null,
        };
        let mut front = CatalogFront(Default::default());
        let (mut out, mut out_half) = (Vec::new(), Vec::new());
        let mut check = Check { front: &mut front, admin_key: base.join("admin.json"), global_dir: global.clone(), fab_global: base.join("fab"), setting: &setting, node: &|_| Ok(None), role: &|_| Ok(None), ready_bounds: (1.0, 60.0), sock: None, release: "rel".into(), apply: true, now: 1000.0 };
        check.run(&mut out).expect("seat_keys run succeeds");
        let text = String::from_utf8_lossy(&out);
        assert!(!global.join("keys/seat-a.json").exists() && text.contains("KEY OWED") && text.contains("--public-half"), "{text}");
        let (half_in, pub_hex) = (base.join("seat-a-pub.json"), hex_encode(&ed25519_public_key(&dregg_seed_key(&[7u8; 64], SDK_KEY_PATH))));
        std::fs::write(&half_in, json!({"public_key_hex": pub_hex, "seat": "seat-a"}).to_string()).unwrap();
        check.run_public_half("seat-a", &half_in, &mut out_half).expect("public half enrols");
        assert!(global.join("keys/public/seat-a.json").exists() && !global.join("keys/seat-a.json").exists());
        // Delta-object form from `fleet settings set seats.isolated_seats --add seat-a` must also classify as isolated.
        let delta_setting = |k: &str| match k {
            "seats.isolated_seats" => json!({"add": ["seat-a"], "drop": []}),
            _ => Value::Null,
        };
        assert!(is_isolated_seat(&delta_setting, "seat-a").unwrap());
        assert!(!is_isolated_seat(&delta_setting, "seat-b").unwrap());
        let _ = std::fs::remove_dir_all(&base);
    }
}
