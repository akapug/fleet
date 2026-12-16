//! The seat-key check: gen3 scripts/move_seat.py `enrol_missing` (and the `ensure_enrolled`, `seat_grants`, `front_catalog`,
//! `mint_own_key` and Estate key-path calls it runs), the pass routes.json timers `seat_keys` runs every
//! `seats.key_check_every` as `fleetd tick seat_keys --enrol-missing --apply`, and the same for one seat
//! (`--seat NAME --enrol-only`, [`Check::run_one`]), which `fleet seat add` runs. Every seat in the serving front's canonical
//! catalog whose own key is missing or not enrolled gets one: minted when it has none (0600, created only, never over a
//! file), enrolled by the front's administrator through identity.add with its declared role, and proved by
//! session.whoami with its own key. A seat whose key lives on another machine is never minted a second key: one whose public
//! half is kept under `<seats.key_dir>/public/` is held, and one whose record names another node ([`other_node`]) and has
//! neither a key nor a half here is owed its half. Gen3 minted for the latter, and the key it made kept the real one out. A
//! path or a record that cannot be read is never read as absent. A held seat is only counted; an owed and a refused one are
//! named every pass and the rest still enrol. The front is asked over its socket, as gen3's script asked it: this pass runs in the
//! timer's process, outside the front, which alone opens its identity store.
//!
//! The estate half (the selected front verified, the estate lock, the socket and the administrator key) is the
//! caller's: `fleetd_front::tick` binds it and hands this a [`Front`].

use crate::identity::{check_private, role_capabilities, SeatKey, SCOPED_SET};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// The setting whose seconds bound one seat's waits on the front (gen3 move_seat.py `READY_SETTING`).
pub const READY_SETTING: &str = "seats.move_front_ready_s";
/// The seconds one `session.whoami` proof of a seat's key may take at the serving release before it reads
/// unasked (gen3 seat_launchers.py `enrolment_answer`: `timeout=estate.settings["seats.adopt_timeout_s"]`,
/// seat_launchers.py:237). The pass's own `CALL_TIMEOUT` cap stands beside it; the setting narrows the ask.
pub const ADOPT_TIMEOUT_SETTING: &str = "seats.adopt_timeout_s";
/// One call's longest wait inside the budget (gen3 `CALL_TIMEOUT_S`).
const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Between two asks of a front that has not answered yet (gen3 `READY_GAP_S`).
const READY_GAP: Duration = Duration::from_millis(500);
/// Where a front keeps the public half of a key that lives on another machine, under the key directory (gen3 `HALF_DIR`).
const HALF_DIR: &str = "public";

/// One call to the front on its own connection, proved by the key file `key`: its answer, or why none came (a dial,
/// a key that will not load, a frame that will not read), which the pass treats as no answer yet.
pub trait Front {
    fn call(&mut self, key: &Path, request: Value, timeout: Duration) -> Result<Value, String>;
}

/// gen3 move_seat.py `Budget`: one deadline for a seat's waits on the front, never renewed.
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

/// What ends the wait of a seat whose key is made on another node: the command that enrols that key's public half here.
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
    /// On another machine, and its public half is kept here.
    Half,
    /// On this other node, which the seat's record names, and this front has neither the key nor its half.
    Node(String),
    /// Nowhere yet: this front's box makes it.
    Unmade,
}

/// What one seat's pass came to, and its line.
enum Outcome {
    Held(String),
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
    /// `seats.move_front_ready_s`'s catalog bounds.
    pub ready_bounds: (f64, f64),
    /// The front's socket, for the stamp (absent when the caller names none).
    pub sock: Option<PathBuf>,
    /// The selected release (the front's release directory name, gen3 the estate's `sha`), for the stamp.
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
        // The O(change) skip (gen3 ff92fb46fc): an --apply pass whose inputs have not moved asks no seat. The catalog
        // read above is unavoidable — it is what proves the roster has not moved.
        let inputs = self.stamp_inputs(&names);
        let now_stamp = crate::enrolstamp::stamp(&inputs);
        let record = crate::enrolstamp::StampRecord::read(&crate::enrolstamp::stamp_path(&self.global_dir));
        let bound = crate::enrolstamp::full_pass_seconds(&|k| (self.setting)(k));
        let now = self.now;
        if self.apply && crate::enrolstamp::may_skip(record.as_ref(), &now_stamp, now, bound) {
            let since = record.as_ref().map(|r| r.at).unwrap_or(0.0);
            let dir = self.key_dir()?;
            let owed: Vec<&str> = names.iter().filter(|seat| matches!(self.custody(&dir, seat), Ok(Custody::Node(_)))).map(String::as_str).collect();
            let _ = writeln!(out, "seat keys: {} catalog seats, unchanged since {} ({:.0}s of {:.0}s); no seat asked{}",
                names.len(), crate::enrolstamp::stamp_line(since), now - since, bound, owed_count(&owed));
            return Ok(());
        }
        let (mut held, mut done, mut owed, mut refused) = (0, 0, Vec::new(), Vec::new());
        for seat in &names {
            match self.budget().and_then(|budget| self.ensure(seat, &names, &budget)) {
                Ok(Outcome::Held(_)) => held += 1,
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
        // A clean --apply pass records the stamp; a refusal records NONE, so the next pass runs whole (gen3's rule). It
        // is taken AFTER the pass, as gen3's is, so a key this pass minted is in it and the next pass finds it unchanged.
        if self.apply && refused.is_empty() {
            let stamp = crate::enrolstamp::stamp(&self.stamp_inputs(&names));
            let _ = crate::enrolstamp::StampRecord { stamp, at: now }
                .write(&crate::enrolstamp::stamp_path(&self.global_dir));
        }
        let named = if refused.is_empty() { String::new() } else { format!(" ({})", refused.join(", ")) };
        let verb = if self.apply { "enrolled" } else { "would enrol" };
        let _ = writeln!(out, "seat keys: {} catalog seats, {held} held, {done} {verb}, {} refused{named}{}", names.len(), refused.len(), owed_count(&owed));
        Ok(())
    }

    /// gen3 `enrol_only`: the pass for the one seat `seat` names, the moment it is added rather than at the timer's next run.
    /// The catalog, the budget and [`Check::ensure`] are the whole pass's own, so what that holds, mints or refuses this does
    /// too. The stamp is the whole pass's record and is neither read nor written here.
    pub fn run_one(&mut self, seat: &str, out: &mut dyn std::io::Write) -> Result<(), String> {
        validate_seat(seat)?;
        let budget = self.budget()?;
        let names = self.catalog(&budget)?;
        let (Outcome::Held(line) | Outcome::Done(line) | Outcome::Owed(line)) = self.ensure(seat, &names, &budget)?;
        let _ = writeln!(out, "{line}");
        Ok(())
    }

    /// The pass's own inputs, for the O(change) stamp (gen3 ff92fb46fc): the release, the front's socket, the
    /// catalog's names, `seats.key_dir`, a stat of each catalog seat's key file and kept public half, and, for a seat with
    /// neither, the other node its record names (the only seats whose record the pass reads).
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
                    _ => String::new(),
                };
                format!("{seat}:{}|{}{node}", crate::enrolstamp::stat_field(&key), crate::enrolstamp::stat_field(&half))
            }).collect(),
        }
    }

    fn budget(&self) -> Result<Budget, String> {
        Budget::new(&(self.setting)(READY_SETTING), self.ready_bounds)
    }

    /// gen3 `front_catalog`: the seat names in the serving front's canonical catalog (`fleet seat catalog --json`, asked
    /// with the administrator), in its order, each once.
    fn catalog(&mut self, budget: &Budget) -> Result<Vec<String>, String> {
        let asked = json!({"op": "cli.run", "words": ["seat", "catalog", "--json"]});
        let reply = self.front.call(&self.admin_key, asked, budget.call_timeout());
        let unanswered = || "the front's canonical seat catalog did not answer; nothing enrolled".to_owned();
        // Name the real reason a call failed (a dial refused, a key that would not load, a frame that would not read):
        // "did not answer" alone once hid `AF_UNIX path too long` (meta 02:07Z, after ae16af9eed).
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

    /// gen3 `enrol_only(..., half_in=path)` / `enrol_half`: enrol a remote seat's public half at this front.
    /// No private key file is created or read here. Refuses if a local key file already exists for `seat`,
    /// if `half_path` is not a strict two-field public half for `seat`, or if a different public half is already kept.
    /// Keeps the half at `<seats.key_dir>/public/<seat>.json` first so no pass mints a competing local key,
    /// enrols through `identity.add`, and proves enrolment via a second `identity.add` answering `unchanged`.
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
        let (role, grants) = self.grants(seat)?;
        let recorded = names.iter().any(|n| n == seat);
        if !self.apply {
            if recorded {
                let _ = writeln!(
                    out,
                    "WOULD ENROL {seat}'s public half ({mark}) as {role} through identity.add with {}; writes nothing",
                    grants.join(", ")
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
            "capabilities": grants,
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
            let _ = writeln!(out, "ENROLLED already: {seat}'s public half ({mark}); existing grants preserved");
            return Ok(());
        }
        match self.add_checked(add_req, &budget) {
            Ok(again) if is_unchanged(&again) => {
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
        match (self.setting)("seats.key_dir").as_str().filter(|d| !d.is_empty()) {
            Some(dir) => Ok(self.global_dir.join(dir)),
            None => Err("seats.key_dir names no seat key directory".into()),
        }
    }

    /// Where `seat`'s key is, by its files here and then its record. What cannot be read is an error, never "not there".
    fn custody(&self, key_dir: &Path, seat: &str) -> Result<Custody, String> {
        if stands(&key_dir.join(format!("{seat}.json")))? {
            return Ok(Custody::Here);
        }
        if half_kept(key_dir, seat)? {
            return Ok(Custody::Half);
        }
        Ok((self.node)(seat)?.map_or(Custody::Unmade, Custody::Node))
    }

    /// gen3 `ensure_enrolled` for one catalog seat.
    fn ensure(&mut self, seat: &str, names: &[String], budget: &Budget) -> Result<Outcome, String> {
        validate_seat(seat)?;
        if !names.iter().any(|n| n == seat) {
            return Err(format!("{seat} is not in the front's canonical seat catalog; record it with fleet seat add first"));
        }
        let key_dir = self.key_dir()?;
        let key = key_dir.join(format!("{seat}.json"));
        let minted = match self.custody(&key_dir, seat).map_err(|why| format!("{why}; nothing was minted"))? {
            Custody::Half => return Ok(Outcome::Held(format!("KEY ELSEWHERE: {seat}'s key lives on another machine and its public half is kept here; \
                nothing minted (--enrol-only --public-half FILE enrols it)"))),
            Custody::Node(node) => return Ok(Outcome::Owed(format!("KEY OWED: {seat}'s record puts it on node {node}, so its key is made there and nothing \
                was minted here; enrol that key's public half with {}", half_command(seat)))),
            Custody::Here => false,
            Custody::Unmade => true,
        };
        let (role, grants) = self.grants(seat)?;
        if minted {
            if !self.apply {
                return Ok(Outcome::Done(format!("WOULD MINT {seat}'s own key and ENROL it as {role} through identity.add with {}; writes nothing",
                    grants.join(", "))));
            }
            mint_own_key(&key)?;
        }
        let public = check_private(&key, "seat key").ok().and_then(|()| SeatKey::load(&key).ok())
            .filter(|k| SeatKey::verify(k.public_hex(), &k.sign(b"keycheck"), b"keycheck"))
            .map(|k| k.public_hex().to_owned())
            .ok_or_else(|| format!("{seat}'s key file is not a private, consistent seat key; it was not replaced, and nothing was enrolled"))?;
        match self.await_key(seat, &key, budget) {
            ("held", _) => return Ok(Outcome::Held(format!("ENROLLED already: {seat}; existing grants and runtime files preserved"))),
            ("absent", _) => {}
            (state, why) => return Err(format!("the seat's key was {state}: {why}")),
        }
        if !self.apply {
            return Ok(Outcome::Done(format!("WOULD ENROL {seat} as {role} through identity.add with {}; writes nothing", grants.join(", "))));
        }
        let add = json!({"op": "identity.add", "kind": "seat", "name": seat, "public_key": public, "role": role, "capabilities": grants});
        self.add(add, budget).map_err(|why| format!("the front would not enroll {seat}: {why}"))?;
        match self.await_key(seat, &key, budget) {
            ("held", _) => {}
            (state, why) => {
                return Err(format!("the front would not enroll {seat}: the add answered ok, and then the seat's key was {state}: {why}"))
            }
        }
        let with = if minted { " with a key minted for it" } else { "" };
        Ok(Outcome::Done(format!("ENROLLED {seat} as {role}{with}; its own key proved session.whoami; no runtime files changed")))
    }

    /// gen3 Estate `await_key_answer` over `key_answer`: held, absent or refused, asked again while the answer is wait.
    fn await_key(&mut self, seat: &str, key: &Path, budget: &Budget) -> (&'static str, String) {
        loop {
            let (state, why) = self.key_answer(seat, key, budget);
            if state != "wait" || budget.left().is_zero() {
                return (state, why);
            }
            budget.pause();
        }
    }

    /// gen3 seat_launchers.py `enrolment_answer`'s `estate.settings["seats.adopt_timeout_s"]`: the setting's
    /// seconds for the seat's `session.whoami`, or `None` when the key does not read as a positive count of
    /// seconds (a catalog-shaped reader answers that value; an unread one leaves the budget's cap to stand).
    fn adopt_timeout(&self) -> Option<Duration> {
        let s = (self.setting)(ADOPT_TIMEOUT_SETTING).as_f64()?;
        if !s.is_finite() || s <= 0.0 {
            return None;
        }
        Duration::try_from_secs_f64(s).ok()
    }

    fn key_answer(&mut self, seat: &str, key: &Path, budget: &Budget) -> (&'static str, String) {
        let timeout = self.adopt_timeout().map(|s| budget.call_timeout().min(s)).unwrap_or_else(|| budget.call_timeout());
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

    /// gen3 Estate `add`: identity.add with the administrator, asked again while nothing answers; a refusal stands.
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

    /// gen3 `seat_grants`: (role, grants) for a fresh enrolment: the role's declared verbs, the role's setting's
    /// additions, and `settings.scoped_set` for an authored project lead (or member, under
    /// `seats.project_member_scoped_settings`), each once in that order.
    fn grants(&self, seat: &str) -> Result<(String, Vec<String>), String> {
        let integrator = (self.setting)("seats.integrator_seat");
        let (role, key) = if integrator.as_str() == Some(seat) {
            ("integrator", "seats.move_integrator_grants")
        } else {
            ("seat", "seats.move_seat_grants")
        };
        let extra = (self.setting)(key);
        let extra: Vec<&str> = extra.as_array().and_then(|a| a.iter().map(|g| g.as_str().filter(|g| !g.is_empty() && !g.contains(','))).collect())
            .ok_or_else(|| format!("{key} isn't a list of capabilities: {extra}"))?;
        let mut out: Vec<String> = Vec::new();
        let declared = role_capabilities(role).map_err(|e| e.to_string())?;
        let led = self.leads(seat)?;
        for cap in declared.into_iter().chain(extra).chain(led.then_some(SCOPED_SET)) {
            if !out.iter().any(|c| c == cap) {
                out.push(cap.to_owned());
            }
        }
        Ok((role.to_owned(), out))
    }

    /// gen3 scopedsettings `lead_grants`' eligibility: an authored team names the seat its lead, or names it at all while
    /// `seats.project_member_scoped_settings` is true. An unreadable team proves nothing; a registry that is there and does
    /// not read refuses the enrolment, naming it, rather than enrolling a lead without its grant.
    fn leads(&self, seat: &str) -> Result<bool, String> {
        let members = (self.setting)("seats.project_member_scoped_settings") == json!(true);
        let want = seat.to_lowercase();
        Ok(crate::duty::authored_teams(&self.global_dir, &self.fab_global)?.iter().flat_map(|(_, team)| team).any(|m| {
            m["seat"].as_str().is_some_and(|s| s.to_lowercase() == want) && (members || m["role"] == json!("lead"))
        }))
    }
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

/// Short public fingerprint of a 64-lowercase-hex public key (gen3 `half_mark`: first 16 hex chars of SHA-256 of raw bytes).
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

/// gen3 `mint_own_key` (seatauth.mint_key_file): the seat's own key in fleet's `<seat>.json` shape, 0600 in a 0700
/// directory, placed by a hard link so a file already there is never replaced. Nothing of it is printed.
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
            ready_bounds: (1.0, 60.0),
            sock: None,
            release: "rel".into(),
            apply: false,
            now: 1000.0,
        }
    }

    /// The catch-all "did not answer" hid `AF_UNIX path too long` behind a refusal that named nothing (meta
    /// 02:07Z, after ae16af9eed): a failed catalogue call must carry the front's own reason in the refusal.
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
}
