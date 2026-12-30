//! THE GUEST DOOR: a waiting row starts one session of a seat that runs on another person's machine, under their login.
//!
//! Such a seat has no pane, no process and no wait here, so nothing on this box could wake it: its rows stood until a
//! person over there opened a window. The chat waker already offers a seat only its pane wakes each row once, at post
//! time and on the beacon pass (fleetd-chat beaconpass.rs `Beacons::wake`); for a guest the front hands that offer to
//! [`SeatsDuty::guest_start`] where a pane seat's line would be typed. No timer and no pass is added.
//!
//! The command (`seats.guest_wake_argv`, then the seat and its sessions a day) answers at once and never carries the
//! row's words: the session reads its own inbox. Exit 0: a session started. Exit 75: not now (one runs, the person has the
//! project open, the day is spent). The judge of "not now" is the machine the session runs on, which alone can see it.
//! After any answer but 0 the row stays owed and the door is not knocked on again for [`RETRY_DEFAULT_S`] (900 s).

use super::*;
use std::time::{Duration, Instant};

/// `<seat>=<sessions a day>` words.
pub const SESSIONS_KEY: &str = "seats.guest_sessions";
pub const WAKE_ARGV_KEY: &str = "seats.guest_wake_argv";
/// Cooldown (seconds) before re-knocking a guest seat's machine after it declined to start a session (900 s).
pub const RETRY_DEFAULT_S: f64 = 900.0;
/// The first words of a started session's receipt, which the waker says in place of its own typed-line words.
pub const STARTED: &str = "started a session of";
/// Under the 15 s a pane host call may take: the waker holds its lock for one knock.
const KNOCK_LIMIT: Duration = Duration::from_secs(10);
const NOT_NOW: i32 = 75;
/// The most of the far machine's words one receipt or refusal carries.
const WORDS_MAX: usize = 200;

/// The `seats.guest_sessions` word that names `seat`: its name as written and its sessions a day.
fn named_in(words: &Value, seat: &str) -> Option<(String, u32)> {
    words.as_array()?.iter().filter_map(Value::as_str).find_map(|word| {
        let (name, day) = word.split_once('=')?;
        let canon = name.trim();
        (!canon.is_empty() && canon.eq_ignore_ascii_case(seat))
            .then(|| day.trim().parse().ok().map(|n| (canon.to_owned(), n)))?
    })
}

/// Whether `seat` is a guest: its gate file stands (`fleet seat guest join` writes it, leave removes it), with its
/// sessions a day from `seats.guest_sessions` (0 when the setting does not name it: the person there starts them).
pub(crate) fn guest_of(words: Option<&Value>, global_dir: &Path, seat: &str) -> Option<(String, u32)> {
    let name = seat.to_ascii_lowercase();
    crate::guest::plain(&name).then_some(())?;
    if !crate::guest::gate_file(global_dir, &name).is_file() {
        return None;
    }
    let day = words.and_then(|w| named_in(w, &name)).map_or(0, |(_, day)| day);
    Some((name, day))
}

/// Whether `seat` runs on another computer, by the gate file the roster's "On another computer" is read from.
pub fn is_guest(global_dir: &Path, seat: &str) -> bool {
    guest_of(None, global_dir, seat).is_some()
}

/// The computer `names` run on, by the ssh name the fleet keeps for it, read off the first of their gate files whose
/// `run.node` reads: `Ok(None)` when no gate of theirs stands or names none (a gate without a `run` does not), `Err` naming
/// why one that stands would not read. The seat's own record is never consulted and none is written: the gate is the
/// guest's own record of where it runs.
pub(crate) fn gate_node(global_dir: &Path, names: &[&str]) -> Result<Option<String>, String> {
    let mut unread = String::new();
    for name in names {
        let path = crate::guest::gate_file(global_dir, name);
        let bytes = match fleetd_infra::fs::read_regular(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => { unread = format!("{} unreadable ({e})", path.display()); continue; }
        };
        let doc = serde_json::from_slice::<Value>(&bytes).ok();
        if doc.as_ref().is_some_and(|doc| doc.is_object() && doc.get("run").is_none()) {
            continue;
        }
        let node = doc
            .and_then(|doc| doc.get("run").and_then(Value::as_object)
                .and_then(|run| run.get("node")).and_then(Value::as_str).map(str::to_owned))
            .filter(|n| !n.trim().is_empty());
        match node {
            Some(node) => return Ok(Some(node)),
            None => { unread = format!("{} names no run.node", path.display()); }
        }
    }
    if unread.is_empty() { Ok(None) } else { Err(unread) }
}

/// The seat rule's fact that a guest runs on another computer, with the computer's own name and when it was last heard
/// from (its chat presence beat: a post or a call of its own). `names` are the seat's own and the one its record is
/// bound to; `last_heard` is read for a guest only.
pub(crate) fn elsewhere(facts: &mut crate::state::Facts, words: Option<Value>, names: &[&str], global_dir: &Path, now: f64, last_heard: impl FnOnce() -> Result<Option<f64>, String>) {
    let Some((_, day)) = names.iter().find_map(|seat| guest_of(words.as_ref(), global_dir, seat)) else { return };
    let heard = match last_heard() {
        Ok(Some(at)) => format!("last heard from {} ago", fleetd_infra::time::age_m_hm(now - at)),
        Ok(None) => "when it was last heard from is not known (no chat beat of it is recorded)".to_owned(),
        Err(why) => format!("when it was last heard from is not known ({why})"),
    };
    // The name the fleet keeps for the guest (its gate file's `run.node`) and what wakes it there: no window of its own
    // stands on that machine, and a session of it starts only when a message comes for it (this module's own rule).
    let on = match gate_node(global_dir, names) {
        Ok(Some(node)) => format!("runs on {node}"),
        Ok(None) => "runs on another computer".to_owned(),
        Err(why) => format!("runs on another computer (its gate file would not say which: {why})"),
    };
    let told = names.iter().find_map(|seat| crate::told::read(global_dir, seat, now).transpose());
    // Its own fresh word that it waits: a session of it stands there, whatever its day count allows fleet to start.
    let how = if day == 0 {
        "its sessions are started there, never here, and it reads its messages itself"
    } else if matches!(&told, Some(Ok(t)) if t.fresh && t.word("state") == Some("waiting")) {
        "it reads its messages itself; if it is gone, a message starts a session of it"
    } else {
        "it has no window there: a session of it starts only when a message comes for it"
    };
    let says = match told {
        Some(Ok(t)) => format!("; it says: {}", t.note()),
        Some(Err(why)) => format!("; {why}"),
        None => String::new(),
    };
    facts.elsewhere = crate::Fact::Bool(true);
    facts.details.insert("elsewhere".into(), format!("{on}; {how}; {heard}{says}"));
}

/// When each guest's door last said no, whether a turn of it ran then, and its words.
pub(super) type Refusals = std::sync::Mutex<BTreeMap<String, (Instant, bool, String)>>;

impl SeatsDuty {
    fn guest_setting(&self, key: &str) -> Option<Value> {
        use crate::host::Settings as _;
        settings::DutyHostSettings { global: &self.global_dir, state_root: &self.state_root }.get(key).ok()
    }

    fn guest_entry(&self, seat: &str) -> Option<(String, u32)> {
        guest_of(self.guest_setting(SESSIONS_KEY).as_ref(), &self.global_dir, seat)
    }

    /// How many sessions a day a waiting row may start for `seat`; None when it is no guest. 0: its person starts them there.
    pub fn guest_sessions(&self, seat: &str) -> Option<u32> {
        self.guest_entry(seat).map(|(_, day)| day)
    }

    /// Whether guest `seat` runs on our key ([`crate::guest::on_our_key`]), not on a person's login.
    pub fn guest_on_our_key(&self, seat: &str) -> bool { crate::guest::on_our_key(&self.global_dir, seat) }

    /// The name of the computer `seat` runs on, read off its own gate file (the one `seats.guest_wake_argv`'s command
    /// reads): `Ok(None)` when the seat is no guest or its gate stands or names none, `Err` naming why one that stands
    /// would not read. A board reads this for a seat whose state word says it runs on another computer; the word itself
    /// is a state word and stays one.
    pub fn guest_node(&self, seat: &str) -> Result<Option<String>, String> {
        if self.guest_entry(seat).is_none() {
            return Ok(None);
        }
        gate_node(&self.global_dir, &[seat])
    }

    /// Ask `seat`'s own machine to start one session, unless the seat is held or said no a moment ago.
    pub fn guest_start(&self, seat: &str) -> TypeAs {
        use crate::host::Holds as _;
        let Some((canon, day)) = self.guest_entry(seat) else {
            return TypeAs::Refused(format!("{seat} is no guest seat (no gate file stands for it)"));
        };
        if day == 0 {
            return TypeAs::Refused(format!("{canon} runs on another computer and reads its messages itself; nothing here starts a session of it"));
        }
        let register = self.register();
        match (DutyHolds { duty: self, register: &register, now: None, asking: None }).hold_episode(&canon) {
            Ok((None, _)) => {}
            Ok((Some(why), _)) => return TypeAs::Held(why),
            Err(e) => return TypeAs::Held(format!("its hold did not read: {e}")),
        }
        let argv: Vec<String> = self.guest_setting(WAKE_ARGV_KEY)
            .and_then(|v| v.as_array().map(|words| words.iter().filter_map(Value::as_str).map(str::to_owned).collect())).unwrap_or_default();
        let Some((program, args)) = argv.split_first() else {
            return TypeAs::Refused(format!("{WAKE_ARGV_KEY} names no command that starts {canon}"));
        };
        // Held across the knock, so two rows posted together knock once.
        let key = canon.to_ascii_lowercase();
        let mut refusals = self.guest_refusals.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let retry_s = self.timings.guest_retry_s.unwrap_or(RETRY_DEFAULT_S);
        let running = || crate::guest::turn_runs(&self.global_dir, &canon, fleetd_infra::time::now_epoch());
        let ran = running();
        if let Some((at, then, why)) = refusals.get(&key) {
            let left = retry_s - at.elapsed().as_secs_f64();
            // A no said while a turn ran ends with that turn: the owed row starts the next one.
            if left > 0.0 && !(*then && !ran) {
                return TypeAs::Refused(format!("{why}; asked again in {} s", left.ceil() as i64));
            }
        }
        let mut cmd = std::process::Command::new(program);
        cmd.args(args).arg(&canon).arg(day.to_string());
        let why = match fleetd_infra::child::bounded(&mut cmd, None, KNOCK_LIMIT) {
            Ok(done) if done.ok() => {
                refusals.remove(&key);
                return TypeAs::Sent(format!("{STARTED} {canon} on its own machine ({})", last_line(&done.out_text())));
            }
            Ok(done) => match done.status.and_then(|s| s.code()) {
                Some(NOT_NOW) => format!("{canon} starts no session now ({})", last_line(&done.err_text())),
                Some(rc) => format!("{canon}'s machine did not start a session: exit {rc} ({})", last_line(&done.err_text())),
                None => format!("{canon}'s machine gave no answer within {} s", KNOCK_LIMIT.as_secs()),
            },
            Err(e) => format!("the command that starts {canon} did not run ({e})"),
        };
        refusals.insert(key, (Instant::now(), ran || running(), why.clone()));
        TypeAs::Refused(why)
    }
}

fn last_line(text: &str) -> String {
    text.lines().map(str::trim).rfind(|l| !l.is_empty()).unwrap_or("no words").chars().take(WORDS_MAX).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;

    struct Estate { root: PathBuf, duty: SeatsDuty }
    impl Drop for Estate {
        fn drop(&mut self) { let _ = std::fs::remove_dir_all(&self.root); }
    }
    impl Estate {
        /// A guest seat `far` (5 a day) whose command notes its words and exits as `<root>/rc` says.
        fn new(tag: &str, retry_s: u64) -> Estate {
            let root = std::env::temp_dir().join(format!("guest-door-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(root.join("seats")).unwrap();
            std::fs::create_dir_all(root.join("remote-seat/gates")).unwrap();
            std::fs::write(root.join("remote-seat/gates/far.json"), "{}").unwrap();
            let knock = root.join("knock");
            std::fs::write(&knock, format!("#!/bin/sh\necho \"$*\" >> {0}/calls\necho up\necho busy there >&2\nexit $(cat {0}/rc)\n", root.display())).unwrap();
            std::fs::set_permissions(&knock, std::fs::Permissions::from_mode(0o755)).unwrap();
            std::fs::write(root.join("settings.json"), json!({SESSIONS_KEY: ["far=5", "broken=x"], WAKE_ARGV_KEY: [knock, "--go"]}).to_string()).unwrap();
            let mut duty = SeatsDuty::new(&root, &root, None);
            duty.timings.guest_retry_s = Some(retry_s as f64);
            let e = Estate { duty, root };
            for seat in ["far", "near"] {
                e.records(json!({"seat": seat, "harness": "vendor-cli", "family": "claude"}));
            }
            e
        }
        fn records(&self, record: Value) {
            let Value::Object(mut map) = record else { unreachable!("a record is an object") };
            let seat = map["seat"].as_str().unwrap().to_owned();
            record::put_map(&self.duty.register(), &seat, &mut map).unwrap();
        }
        fn answers(&self, rc: i32) { std::fs::write(self.root.join("rc"), rc.to_string()).unwrap(); }
        fn calls(&self) -> Vec<String> {
            std::fs::read_to_string(self.root.join("calls")).unwrap_or_default().lines().map(str::to_owned).collect()
        }
    }

    #[test]
    fn a_waiting_row_starts_one_session_with_the_seat_and_its_day_and_only_for_a_guest() {
        let e = Estate::new("start", 900);
        e.answers(0);
        assert_eq!((e.duty.guest_sessions("FAR"), e.duty.guest_sessions("near"), e.duty.guest_sessions("broken")), (Some(5), None, None));
        assert_eq!(e.duty.guest_start("far"), TypeAs::Sent("started a session of far on its own machine (up)".into()));
        assert!(matches!(e.duty.guest_start("near"), TypeAs::Refused(ref w) if w.contains("no guest seat")));
        assert_eq!(e.calls(), vec!["--go far 5"], "the row's words never travel; near starts nothing");
    }

    #[test]
    fn a_machine_that_says_not_now_is_left_alone_until_the_retry() {
        let e = Estate::new("later", 900);
        e.answers(75);
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Refused(ref w) if w.contains("starts no session now (busy there)")));
        e.answers(0);
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Refused(ref w) if w.contains("asked again in")));
        assert_eq!(e.calls().len(), 1, "one knock inside the retry: {:?}", e.calls());

        // Control: with no wait between knocks the same second row does start one.
        let e = Estate::new("at-once", 0);
        e.answers(75);
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Refused(_)));
        e.answers(0);
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Sent(_)));
        assert_eq!(e.calls().len(), 2);

        // A turn that ran when the door said no and has ended since lifts the hold: the row starts the next one.
        let e = Estate::new("ended", 900);
        let turn = fleetd_infra::fs::LockGuard::try_exclusive(&e.root.join("remote-seat/gates/far.turns")).unwrap();
        e.answers(75);
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Refused(_)));
        e.answers(0);
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Refused(ref w) if w.contains("asked again in")));
        drop(turn);
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Sent(_)), "{:?}", e.calls());
        assert_eq!(e.calls().len(), 2);
    }

    #[test]
    fn a_held_guest_is_not_started() {
        let e = Estate::new("held", 900);
        e.answers(0);
        e.records(json!({"seat": "far", "harness": "vendor-cli", "desired_down": {"by": "lead"}}));
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Held(_)));
        assert!(e.calls().is_empty(), "{:?}", e.calls());
    }

    #[test]
    fn guest_start_canonicalizes_seat_for_cooldown_and_command_argv() {
        let e = Estate::new("case", 900);
        e.answers(75);
        assert!(matches!(e.duty.guest_start("far"), TypeAs::Refused(ref w) if w.contains("starts no session now")));
        e.answers(0);
        // Case variant must share the same refusal cooldown and must not bypass RETRY_DEFAULT_S.
        assert!(matches!(e.duty.guest_start("FAR"), TypeAs::Refused(ref w) if w.contains("asked again in")));
        assert_eq!(e.calls(), vec!["--go far 5"], "case variant must not bypass retry cooldown: {:?}", e.calls());

        // Starting via an uppercase variant passes the configured canonical seat name to guest_wake_argv.
        let e2 = Estate::new("case-argv", 900);
        e2.answers(0);
        assert_eq!(e2.duty.guest_start("FAR"), TypeAs::Sent("started a session of far on its own machine (up)".into()));
        assert_eq!(e2.calls(), vec!["--go far 5"], "argv must carry canonical seat name: {:?}", e2.calls());
    }

    // danger: login: seats.guest_sessions only sets turns-a-day for an enrolled guest whose gate file stands;
    // naming an unenrolled seat (or a local pane seat with =0 or >0) must not mark it a guest or invoke guest_wake_argv.
    #[test]
    fn a_name_without_a_gate_file_in_guest_sessions_starts_nothing() {
        let e = Estate::new("no-gate", 900);
        e.answers(0);
        let knock = e.root.join("knock");
        // Sidecar metadata files (e.g. `<seat>.seen.json`, guest.rs:800) share `gates/`; plain() must reject them.
        std::fs::write(e.root.join("remote-seat/gates/far.seen.json"), "{}").unwrap();
        std::fs::write(
            e.root.join("settings.json"),
            json!({SESSIONS_KEY: ["far=5", "far.seen=5", "stranger=5", "near=0", "--flag=5"], WAKE_ARGV_KEY: [knock, "--go"]}).to_string(),
        ).unwrap();
        assert_eq!(e.duty.guest_sessions("far"), Some(5));
        for unenrolled in ["far.seen", "stranger", "near", "--flag"] {
            assert_eq!(e.duty.guest_sessions(unenrolled), None, "{unenrolled} has no gate file");
            assert!(matches!(e.duty.guest_start(unenrolled), TypeAs::Refused(ref w) if w.contains("no guest seat")));
        }
        assert!(e.calls().is_empty(), "unenrolled names must never invoke guest_wake_argv: {:?}", e.calls());
    }
}
