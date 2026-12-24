//! 1. The next front is the unit's own command, read from its unit file and drop-ins as the manager holds them after a
//!    daemon-reload (`next_front`), started beside this one with the held socket as descriptor 3 (sd_listen_fds) and
//!    the accept gate (`FLEETD_ACCEPT_GATE`, listen.rs `Gate`) beside the socket.
//! 2. It builds everything while this front serves, says `armed <pid> store` on the gate and waits there. This front lets
//!    the identity store go and says `store`; the next one opens it, answers a verb and a hook of its own and says
//!    `serves`. A store that is held or busy keeps this front serving; past fleetd.handover_arm_s it takes the store back.
//! 3. Under a manager this front names it the unit's main process (`MAINPID=`) and reads that back (`systemctl show`):
//!    an old main process that exits first reads as the service ending, and the manager would stop the unit, the next
//!    front with it. A name the manager never reads is named back and the next front stopped; this front serves on.
//! 4. This front says `stopping`, frees its web ports, leaves its accept loop, then says `go`: the next front takes the
//!    dials queued on the socket meanwhile, binds the web ports and says `ready`.
//! 5. This front serves what it had admitted to its end (the stop drain), stops its duties and exits 0.

use crate::listen::{ACCEPT_GATE_ENV, GATE_GO, GATE_SERVES, GATE_STORE};
use crate::server::Front;
use std::io::{BufRead, BufReader, ErrorKind, Read, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// How a reload ended.
#[derive(Debug, PartialEq, Eq)]
pub enum Reload {
    /// The next front (its pid) serves the socket: this one drains what it admitted and exits 0.
    Yielded(u32),
    /// Nothing moved, and why: this front serves on.
    Kept(String),
    /// The socket went to the next front (its pid), but the manager read neither front as the unit's main process, or the
    /// gate did not carry the go: this front drains and exits non-zero, a failure the manager can see.
    Lost(u32, String),
}

/// The unit file a reload reads the next front from when no service manager runs the front (a test, a hand start).
/// Under a manager the unit's own files are read, as the manager holds them.
pub const UNIT_FILE_ENV: &str = "FLEETD_RELOAD_UNIT_FILE";

/// The gate's name beside the held socket (go/staging/handover.go `gateSock`).
pub const GATE_SOCK: &str = "gate.sock";

/// Runs the next front as a manager starts one: its own pid is LISTEN_PID, and descriptor 3 is the one socket.
const ACTIVATE: &str = r#"LISTEN_PID=$$; LISTEN_FDS=1; export LISTEN_PID LISTEN_FDS; exec "$0" "$@""#;

/// The longest gate line read: "armed <pid>" and its newline, with room.
const GATE_LINE_MAX: u64 = 64;

/// The most a front that handed its socket over spends past its drain before it exits (closing the store, ending its
/// children): what is left then ends with the process.
pub const EXIT_TAIL: Duration = Duration::from_secs(2);

/// How long a reload waits for admitted identity mutations (including multi-step rollbacks) and
/// active identity-store operations to finish before sending `go`: idle reloads finish in under a
/// millisecond, normal multi-step mutations complete well inside this window, and bounding it
/// keeps a wedged mutation from stalling handover past the client's 2 s hello deadline.
const STORE_RETIRE_WAIT: Duration = Duration::from_secs(1);

/// The front a next front replaces, `<pid>:<start time>` (fleetd_infra::proc::process_starttime).
const FROM_ENV: &str = "FLEETD_HANDOVER_FROM";
/// The release that served, for a next front that cannot start to run in its place: its binary, the sha256 of the image
/// that ran, and its working directory.
const PREVIOUS_ENV: &str = "FLEETD_HANDOVER_PREVIOUS";
const PREVIOUS_SHA256_ENV: &str = "FLEETD_HANDOVER_PREVIOUS_SHA256";
const PREVIOUS_CWD_ENV: &str = "FLEETD_HANDOVER_PREVIOUS_CWD";
/// The words that release was started with, a JSON object under its sha256: a front of an earlier release leaves it in its
/// environment, and the words of another image are not its own.
const PREVIOUS_ARGS_ENV: &str = "FLEETD_HANDOVER_PREVIOUS_ARGS";
/// Seconds an ungated start waits for the identity store another opening holds: set only for the release a failed next
/// front falls back to, whose store the front it replaced may still be letting go of.
pub const STORE_WAIT_ENV: &str = "FLEETD_HANDOVER_STORE_WAIT_S";
/// Test fixture (debug builds only): a next front that says this fails just after its gate opens.
#[cfg(debug_assertions)]
pub const FAIL_AFTER_GO_ENV: &str = "FLEETD_HANDOVER_FAIL_AFTER_GO";
/// Test fixture (debug builds only): a next front that reads this many milliseconds here holds that long just after its
/// gate opens, before it opens the identity store, as a store the replaced front is slow to let go of holds it on the hub.
#[cfg(debug_assertions)]
pub const HOLD_AFTER_GO_ENV: &str = "FLEETD_HANDOVER_HOLD_AFTER_GO_MS";
/// Test fixture (debug builds only): a next front that reads a relative or absolute path here waits after
/// `announce_start` until that file appears (capped at [`HOLD_AFTER_GO_RELEASE_MAX`]), so a reload test can park the
/// successor deterministically before its identity store opens instead of racing a fixed sleep against scheduling.
#[cfg(debug_assertions)]
pub const HOLD_AFTER_GO_RELEASE_ENV: &str = "FLEETD_HANDOVER_HOLD_AFTER_GO_RELEASE";
/// Safety cap on [`HOLD_AFTER_GO_RELEASE_ENV`] so a test that panics before releasing never parks a debug successor forever.
#[cfg(debug_assertions)]
pub const HOLD_AFTER_GO_RELEASE_MAX: Duration = Duration::from_secs(30);
/// Said to a next front whose store this front lets go of before the socket: it arms `armed <pid> store` (listen.rs `Gate`).
/// A next front of an earlier release does not read it, arms `armed <pid>`, and is handed both at once. It carries the same
/// `<pid>:<start>` as [`FROM_ENV`]: that earlier release never takes it out of its environment, so its own next front
/// inherits it, and a bare yes would be read as that release's word (it knows no store-first gate and refuses it).
const STORE_FIRST_ENV: &str = "FLEETD_HANDOVER_STORE_FIRST";
const HANDOVER_ENVS: &[&str] = &[STORE_FIRST_ENV, FROM_ENV, PREVIOUS_ENV, PREVIOUS_SHA256_ENV, PREVIOUS_CWD_ENV, PREVIOUS_ARGS_ENV, STORE_WAIT_ENV];

/// How long a next front waits for the identity store once its gate opened: the front it replaces drains for at most
/// `stop_budget` and exits within [`EXIT_TAIL`] after, and this waits one more [`EXIT_TAIL`] past both, so the two never
/// run out together.
pub fn store_wait(stop_budget: Duration) -> Duration {
    stop_budget.saturating_add(EXIT_TAIL).saturating_add(EXIT_TAIL)
}

/// One reload, as the serving front: see the module doc.
pub fn reload(front: &Front) -> Reload {
    let s = &front.settings;
    let managed = std::env::var_os("INVOCATION_ID").is_some();
    if managed && std::env::var_os("NOTIFY_SOCKET").is_none() {
        return Reload::Kept(
            "its unit is not Type=notify (no NOTIFY_SOCKET), so the manager could not be told the next front's pid; \
             restart it instead"
                .into(),
        );
    }
    if !front.socket_passed() {
        return Reload::Kept(
            "this front bound its own socket, which its stop unlinks; only a socket the service manager holds is handed \
             over; restart it instead"
                .into(),
        );
    }
    let unit = match managed.then(own_unit).transpose() {
        Ok(unit) => unit,
        Err(e) => return Reload::Kept(e),
    };
    let next = match next_front(unit.as_deref(), s.handover_adopt) {
        Ok(next) => next,
        Err(e) => return Reload::Kept(format!("the next front does not read: {e}")),
    };
    if front.store_is_handing() {
        return Reload::Kept("the identity store let go for the last next front is not back yet; reload again once it is".into());
    }
    let gate_path = front.socket.with_file_name(GATE_SOCK);
    let gate = match open_gate(&gate_path) {
        Ok(gate) => gate,
        Err(e) => return Reload::Kept(format!("accept gate {}: {e}", gate_path.display())),
    };
    let mut cmd = Command::new("/bin/sh");
    // The unit's environment as its files say it now, under the handover's own words below: an allocator or profiling
    // change in a drop-in takes effect at a reload, with no restart and its gap.
    match &next.env {
        Ok(env) => {
            env.apply(&mut cmd);
            if !env.is_empty() {
                eprintln!("fleetd: reload: the next front starts with its unit's environment as the manager holds it now ({})", env.keys());
            }
        }
        Err(why) => eprintln!("fleetd: reload: the next front keeps this front's environment: {why}"),
    }
    cmd.arg("-c").arg(ACTIVATE).args(&next.argv).env(ACCEPT_GATE_ENV, &gate_path).stdin(Stdio::null());
    #[cfg(debug_assertions)]
    cmd.env_remove(crate::startlog::HOLD_AFTER_READY_ENV);
    let own = std::process::id();
    if let Some(start) = fleetd_infra::proc::process_starttime(own) {
        let me = format!("{own}:{start}");
        cmd.env(FROM_ENV, &me).env(STORE_FIRST_ENV, &me);
    } else {
        cmd.env_remove(STORE_FIRST_ENV);
    }
    match previous_release() {
        Ok(prev) => {
            cmd.env(PREVIOUS_ENV, &prev.exe).env(PREVIOUS_SHA256_ENV, &prev.sha256).env(PREVIOUS_CWD_ENV, &prev.cwd).env(PREVIOUS_ARGS_ENV, serde_json::json!({ (prev.sha256.as_str()): prev.args }).to_string());
        }
        Err(why) => eprintln!("fleetd: reload: the next front gets no release to fall back to: {why}"),
    }
    if let Some(dir) = &next.cwd {
        cmd.current_dir(dir);
    }
    let said = next.argv.join(" ");
    let mut child = match front.spawn_successor(&mut cmd) {
        Ok(child) => child,
        Err(e) => {
            close_gate(gate, &gate_path);
            return Reload::Kept(format!("the next front {said} did not start: {e}"));
        }
    };
    let pid = child.id();
    let began = Instant::now();
    let stop = |child: &mut Child, gate: UnixListener, why: String| {
        let _ = child.kill();
        let _ = child.wait();
        close_gate(gate, &gate_path);
        front.take_store_back();
        Reload::Kept(format!("{why}; the next front ({said}, pid {pid}) was stopped, having taken nothing"))
    };
    let (mut conn, store_first) = match armed(&gate, &mut child, began + s.handover_arm, s.stop_poll) {
        Ok(armed) => armed,
        Err(why) => return stop(&mut child, gate, why),
    };
    // The store goes first, the socket last: this front answers every dial until the next one holds the store and has
    // answered its own calls. Two fronts cannot hold the store at once (writer.lock), so a call that needs it meanwhile
    // waits: answered here when the handover is given up, refused STORE_CLOSED when the next front takes over.
    let retire_wait = s.stop_budget.min(STORE_RETIRE_WAIT);
    if store_first {
        if let Err(why) = serves_with_the_store(front, &mut conn, &mut child, retire_wait, began + s.handover_arm, s.stop_poll) {
            return stop(&mut child, gate, why);
        }
    }
    let mut lost = None;
    if let Some(unit) = &unit {
        // The manager watches its main process: disarm this front's watchdog before the next front is named it, so the
        // next front's start is never timed against this one's keepalives; it arms the watchdog from its own loop. A
        // reload that keeps this front arms it again at once (lib.rs, Reload::Kept; watchdog.rs release).
        front.watchdog().hold();
        let named = name_main(unit, pid, s.handover_adopt, s.stop_poll, &mut || alive(&mut child));
        if let Err(why) = named {
            match name_main(unit, std::process::id(), s.handover_adopt, s.stop_poll, &mut || Ok(())) {
                Ok(()) => return stop(&mut child, gate, format!("{why}; the manager reads this front as the main process again")),
                Err(back) if alive(&mut child).is_err() => {
                    return stop(&mut child, gate, format!("{why}; {back}; the next front ended, so this front serves on"))
                }
                Err(back) => {
                    // Neither pid reads as the main process: the next front serves, the last word names it, and this
                    // front's exit is a failure the manager sees if it still holds this one.
                    crate::phase::sd_notify(&format!("MAINPID={pid}\nREADY=1"));
                    lost = Some(format!("the unit's main process is unknown ({why}; {back})"));
                }
            }
        }
    }
    if !front.yield_socket() {
        eprintln!("fleetd: reload: the accept loop did not leave inside fleetd.stop_budget_s; the next front takes the socket beside it");
    }
    if store_first {
        front.store_handed_over();
    } else if !front.retire_identity_store(retire_wait) {
        eprintln!(
            "fleetd: reload: an identity mutation or store operation remained busy past {:.2} s; the next front will wait for drain/exit",
            retire_wait.as_secs_f64()
        );
    }
    let go = conn.write_all(format!("{GATE_GO}\n").as_bytes()).and_then(|()| conn.flush());
    drop(conn);
    close_gate(gate, &gate_path);
    if let Err(e) = go {
        let _ = child.kill();
        return Reload::Lost(pid, format!("the gate did not carry {GATE_GO} to pid {pid}: {e}; nothing serves the socket until the manager restarts the unit"));
    }
    eprintln!("fleetd: reload: pid {pid} ({said}) takes the socket, {:.2} s after it started", began.elapsed().as_secs_f64());
    match lost {
        None => Reload::Yielded(pid),
        Some(why) => Reload::Lost(pid, why),
    }
}

/// The gate a successor arms at: a fresh 0600 socket beside the held one, polled, never blocked on.
fn open_gate(path: &Path) -> std::io::Result<UnixListener> {
    match std::fs::remove_file(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let gate = fleetd_infra::accept::via_dir(path, |p| UnixListener::bind(p))?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    gate.set_nonblocking(true)?;
    Ok(gate)
}

/// Close the gate: a successor still waiting at it refuses its start (listen.rs `Gate`).
fn close_gate(gate: UnixListener, path: &Path) {
    drop(gate);
    let _ = std::fs::remove_file(path);
}

fn alive(child: &mut Child) -> Result<(), String> {
    match child.try_wait() {
        Ok(None) => Ok(()),
        Ok(Some(status)) => Err(format!("the next front ended ({status})")),
        Err(e) => Err(format!("the next front cannot be read: {e}")),
    }
}

/// Wait, until `deadline`, for the very child this front started to dial the gate and say `armed <its pid>`.
fn armed(gate: &UnixListener, child: &mut Child, deadline: Instant, poll: Duration) -> Result<(UnixStream, bool), String> {
    let pid = child.id();
    loop {
        alive(child)?;
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("the next front did not arm at its gate within fleetd.handover_arm_s".to_owned());
        }
        let conn = match gate.accept() {
            Ok((conn, _)) => conn,
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                std::thread::sleep(poll.min(left));
                continue;
            }
            Err(e) if fleetd_infra::nofile::is_fd_exhausted(&e) => {
                return Err(fleetd_infra::nofile::format_accept_emfile("handover-gate", &e));
            }
            Err(e) => return Err(format!("the gate: {e}")),
        };
        // Only the child this front started arms its gate.
        match fleetd_infra::peer::peer_credentials(&conn) {
            Ok(peer) if u32::try_from(peer.pid()).ok() == Some(pid) => {}
            _ => continue,
        }
        conn.set_nonblocking(false).map_err(|e| format!("the gate: {e}"))?;
        conn.set_read_timeout(Some(left)).map_err(|e| format!("the gate: {e}"))?;
        let mut line = String::new();
        BufReader::new((&conn).take(GATE_LINE_MAX))
            .read_line(&mut line)
            .map_err(|e| format!("the gate's armed line: {e}"))?;
        let said = line.trim();
        let store_first = said == format!("armed {pid} {GATE_STORE}");
        if !store_first && said != format!("armed {pid}") {
            return Err(format!("the gate read {said:?}, not armed {pid}"));
        }
        return Ok((conn, store_first));
    }
}

/// Let the store go and wait, until `deadline` at most, until the next front says it holds it and answers its own calls. This
/// front's accept loop serves on meanwhile. An op still inside the store is asked for again every `poll`.
fn serves_with_the_store(front: &Front, conn: &mut UnixStream, child: &mut Child, retire: Duration, deadline: Instant, poll: Duration) -> Result<(), String> {
    let mut let_go = front.hand_store_over(retire);
    conn.write_all(format!("{GATE_STORE}\n").as_bytes()).and_then(|()| conn.flush()).map_err(|e| format!("the gate did not carry {GATE_STORE}: {e}"))?;
    let mut said = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err("the next front did not serve with the identity store within fleetd.handover_arm_s".to_owned());
        }
        conn.set_read_timeout(Some(poll.min(left).max(Duration::from_millis(1)))).map_err(|e| format!("the gate: {e}"))?;
        let mut byte = [0u8; 1];
        match conn.read(&mut byte) {
            Ok(0) => return Err(alive(child).err().unwrap_or_else(|| "the next front closed its gate: its own words say why".to_owned())),
            Ok(_) if byte[0] == b'\n' => break,
            Ok(_) if said.len() as u64 >= GATE_LINE_MAX => return Err("the gate said more than a word".to_owned()),
            Ok(_) => said.push(byte[0]),
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                if !let_go { let_go = front.hand_store_over(Duration::ZERO); }
            }
            Err(e) => return Err(format!("the gate: {e}")),
        }
    }
    if said == GATE_SERVES.as_bytes() { Ok(()) } else { Err(format!("the gate read {:?}, not {GATE_SERVES}", String::from_utf8_lossy(&said))) }
}

/// Name `pid` the unit's main process (sd_notify `MAINPID=`) and read it back from the manager inside `within`.
fn name_main(
    unit: &str,
    pid: u32,
    within: Duration,
    poll: Duration,
    alive: &mut dyn FnMut() -> Result<(), String>,
) -> Result<(), String> {
    crate::phase::sd_notify(&format!("MAINPID={pid}\nREADY=1"));
    let until = Instant::now() + within;
    loop {
        alive()?;
        let read = systemctl(&["show", "--property=MainPID", "--value", "--", unit], within);
        if read.as_deref().map(str::trim) == Ok(pid.to_string().as_str()) {
            return Ok(());
        }
        if Instant::now() >= until {
            return Err(format!("the manager never read pid {pid} as {unit}'s MainPID within fleetd.handover_adopt_s (last: {read:?})"));
        }
        std::thread::sleep(poll);
    }
}

/// One bounded systemctl read, of the user manager unless this is root.
fn systemctl(args: &[&str], within: Duration) -> Result<String, String> {
    let mut cmd = Command::new("systemctl");
    if fleetd_infra::peer::effective_uid() != 0 {
        cmd.arg("--user");
    }
    cmd.args(args);
    let out = fleetd_infra::child::bounded(&mut cmd, None, within).map_err(|e| format!("systemctl: {e}"))?;
    if !out.ok() {
        return Err(format!("systemctl {}: {:?} {}", args.join(" "), out.code(), out.err_text().trim()));
    }
    Ok(out.out_text())
}

/// The service unit this process runs in: the last `.service` of its unified cgroup.
fn own_unit() -> Result<String, String> {
    let raw = fleetd_infra::fs::read_regular(Path::new("/proc/self/cgroup")).map_err(|e| format!("/proc/self/cgroup: {e}"))?;
    let raw = String::from_utf8_lossy(&raw);
    raw.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .and_then(|path| path.rsplit('/').find(|part| part.ends_with(".service")))
        .map(str::to_owned)
        .ok_or_else(|| format!("/proc/self/cgroup names no service unit: {}", raw.trim()))
}

/// What the next front runs: its command, its working directory and its environment, as its unit says them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NextFront {
    pub argv: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// The unit's `Environment=` and `UnsetEnvironment=` as its files say them now, or why they cannot be applied as the
    /// manager would apply them; the next front then keeps this front's environment.
    pub env: Result<UnitEnv, String>,
}

/// A unit's environment words, in the manager's order: each `Environment=` assignment (a later one of a key replaces it,
/// an empty `Environment=` clears those before it), then each `UnsetEnvironment=` name, which removes a key whatever set
/// it. Applied over this front's own environment, so a key the unit no longer names at all stays as this front had it:
/// `UnsetEnvironment=` names it out, or a restart drops it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UnitEnv {
    pub set: Vec<(String, String)>,
    pub unset: Vec<String>,
}

impl UnitEnv {
    fn is_empty(&self) -> bool {
        self.set.is_empty() && self.unset.is_empty()
    }

    /// The keys, never the values (a unit's environment can carry a secret).
    fn keys(&self) -> String {
        let set: Vec<&str> = self.set.iter().map(|(k, _)| k.as_str()).collect();
        format!("set {}; unset {}", set.join(" "), self.unset.join(" "))
    }

    fn apply(&self, cmd: &mut Command) {
        for (key, value) in &self.set {
            cmd.env(key, value);
        }
        for key in &self.unset {
            cmd.env_remove(key);
        }
    }

    fn assign(&mut self, value: &str) -> Result<(), String> {
        if value.is_empty() {
            self.set.clear();
            return Ok(());
        }
        for word in split_words(value, "Environment=", false)? {
            let (key, val) = word.split_once('=').filter(|(k, _)| env_name(k)).ok_or_else(|| {
                "the unit's Environment= is not a valid KEY=VALUE assignment".to_owned()
            })?;
            self.set.retain(|(k, _)| k != key);
            self.set.push((key.to_owned(), val.to_owned()));
        }
        Ok(())
    }

    fn unassign(&mut self, value: &str) -> Result<(), String> {
        if value.is_empty() {
            self.unset.clear();
            return Ok(());
        }
        for word in split_words(value, "UnsetEnvironment=", false)? {
            if !env_name(&word) {
                return Err("the unit's UnsetEnvironment= must use a bare name on reload".into());
            }
            self.unset.retain(|k| *k != word);
            self.unset.push(word);
        }
        Ok(())
    }
}

/// A name a unit may assign: letters, digits and `_`, not starting with a digit.
fn env_name(key: &str) -> bool {
    !key.is_empty() && !key.starts_with(|c: char| c.is_ascii_digit()) && key.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
}

/// The next front: from `FLEETD_RELOAD_UNIT_FILE` when it is set, else from `unit`'s file and drop-ins as the manager
/// holds them (FragmentPath, then DropInPaths in order).
fn next_front(unit: Option<&str>, within: Duration) -> Result<NextFront, String> {
    let files: Vec<PathBuf> = match std::env::var_os(UNIT_FILE_ENV).filter(|v| !v.is_empty()) {
        Some(file) => vec![PathBuf::from(file)],
        None => {
            let unit = unit.ok_or_else(|| format!("no service manager runs this front and {UNIT_FILE_ENV} names no unit file"))?;
            let shown = systemctl(&["show", "--property=FragmentPath", "--property=DropInPaths", "--", unit], within)?;
            let mut files = Vec::new();
            for key in ["FragmentPath=", "DropInPaths="] {
                let value = shown.lines().find_map(|l| l.strip_prefix(key)).unwrap_or_default();
                files.extend(value.split_whitespace().map(PathBuf::from));
            }
            if files.is_empty() {
                return Err(format!("the manager names no unit file for {unit}"));
            }
            files
        }
    };
    let texts = files
        .iter()
        .map(|f| {
            fleetd_infra::fs::read_regular(f)
                .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
                .map_err(|e| format!("{}: {e}", f.display()))
        })
        .collect::<Result<Vec<_>, _>>()?;
    next_front_from_units(&texts)
}

/// The command a unit's files start, read in the manager's order: each `[Service]` section's `ExecStart=` (an empty one
/// clears those before it) and `WorkingDirectory=`, the last one standing. A command this cannot run exactly as the manager
/// would (a specifier, an environment expansion, an exec prefix other than `-`) is refused, never guessed.
pub fn next_front_from_units(texts: &[String]) -> Result<NextFront, String> {
    let (mut exec, mut cwd): (Option<String>, Option<String>) = (None, None);
    let mut env = Ok(UnitEnv::default());
    let mut has_env_file = false;
    for text in texts {
        let mut section = String::new();
        let mut logical = String::new();
        for raw in text.lines() {
            if let Some(head) = raw.strip_suffix('\\') {
                logical.push_str(head);
                logical.push(' ');
                continue;
            }
            logical.push_str(raw);
            let line = std::mem::take(&mut logical);
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
                continue;
            }
            if line.starts_with('[') {
                section = line.to_owned();
                continue;
            }
            let Some((key, value)) = line.split_once('=').filter(|_| section == "[Service]") else {
                continue;
            };
            match key.trim() {
                "ExecStart" => exec = Some(value.trim().to_owned()).filter(|v| !v.is_empty()),
                "WorkingDirectory" => cwd = Some(value.trim().to_owned()),
                "Environment" => env = env.and_then(|mut e: UnitEnv| e.assign(value.trim()).map(|()| e)),
                "UnsetEnvironment" => env = env.and_then(|mut e: UnitEnv| e.unassign(value.trim()).map(|()| e)),
                "EnvironmentFile" => has_env_file = !value.trim().is_empty(),
                _ => {}
            }
        }
    }
    let exec = exec.ok_or("the unit has no ExecStart= in [Service]")?;
    if has_env_file {
        env = Err("the unit uses EnvironmentFile=, which a reload does not read as the manager would".into());
    }
    let mut argv = split_exec(&exec)?;
    let first = argv.first_mut().ok_or("the unit's ExecStart= is empty")?;
    if let Some(rest) = first.strip_prefix('-') {
        *first = rest.to_owned();
    }
    if first.starts_with(['@', ':', '+', '!']) || !first.starts_with('/') {
        return Err(format!("the unit's ExecStart= runs {first:?}, not an absolute path without an exec prefix"));
    }
    let cwd = match cwd {
        None => None,
        Some(dir) => {
            let dir = dir.strip_prefix('-').unwrap_or(&dir).to_owned();
            if !dir.starts_with('/') {
                return Err(format!("the unit's WorkingDirectory= is {dir:?}, not an absolute path"));
            }
            Some(PathBuf::from(dir))
        }
    };
    Ok(NextFront { argv, cwd, env })
}

/// systemd's splitting of the words a unit writer produces: whitespace-separated words, single and double quotes,
/// backslash escapes, and `%%`/`$$` for a literal `%`/`$`. A specifier or an environment expansion is refused.
pub fn split_exec(line: &str) -> Result<Vec<String>, String> {
    split_words(line, "ExecStart=", true)
}

/// `split_exec` for the setting `key`; `dollar` is whether `$` expands there (it does in ExecStart=, never in
/// Environment=, where it is a plain character).
fn split_words(line: &str, key: &str, dollar: bool) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut in_word = false;
    let mut quote: Option<char> = None;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (None, c) if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut word));
                    in_word = false;
                }
            }
            (None, '\'' | '"') => {
                quote = Some(c);
                in_word = true;
            }
            (Some(q), c) if c == q => quote = None,
            (q, '\\') if q != Some('\'') => {
                in_word = true;
                match chars.next() {
                    Some('n') => word.push('\n'),
                    Some('t') => word.push('\t'),
                    Some(e @ ('\\' | '"' | '\'' | ' ')) => word.push(e),
                    other if dollar => return Err(format!("the unit's {key} has an escape not expanded here: \\{other:?}")),
                    _ => return Err(format!("the unit's {key} has an escape not expanded here")),
                }
            }
            (_, '%') => {
                in_word = true;
                if chars.next_if_eq(&'%').is_none() {
                    return Err(format!("the unit's {key} has a unit specifier (%x), not expanded here"));
                }
                word.push('%');
            }
            (q, '$') if dollar && q != Some('\'') => {
                in_word = true;
                if chars.next_if_eq(&'$').is_none() {
                    return Err(format!("the unit's {key} expands an environment variable, not expanded here"));
                }
                word.push('$');
            }
            (_, c) => {
                in_word = true;
                word.push(c);
            }
        }
    }
    if quote.is_some() {
        return Err(format!("the unit's {key} has an unclosed quote"));
    }
    if in_word {
        out.push(word);
    }
    Ok(out)
}


/// The release this front runs, as a next front that cannot start would run it in its place.
struct Previous {
    exe: PathBuf,
    sha256: String,
    cwd: PathBuf,
    args: Vec<String>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ExeMetaKey {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
    ctime: i64,
    ctime_nsec: i64,
}

fn exe_meta_key(path: &Path) -> std::io::Result<Option<ExeMetaKey>> {
    use std::os::unix::fs::MetadataExt;
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Ok(None);
    }
    Ok(Some(ExeMetaKey {
        dev: meta.dev(),
        ino: meta.ino(),
        len: meta.len(),
        mtime: meta.mtime(),
        mtime_nsec: meta.mtime_nsec(),
        ctime: meta.ctime(),
        ctime_nsec: meta.ctime_nsec(),
    }))
}

fn exe_sha256_cache_path(uid: u32, key: ExeMetaKey) -> PathBuf {
    std::env::temp_dir().join(format!(
        "fleetd-exe-sha256-{uid}-{}-{}-{}-{}-{}.hex",
        key.dev, key.ino, key.len, key.mtime, key.mtime_nsec
    ))
}

fn read_cached_exe_sha256(path: &Path, uid: u32, key: ExeMetaKey) -> Option<String> {
    use std::os::unix::fs::MetadataExt;
    // Fail-closed: O_NOFOLLOW | O_NONBLOCK open + fstat on the opened fd + own uid + not group/world writable.
    let (bytes, cut, meta) = fleetd_infra::fs::read_no_follow_meta(path, 256, false).ok()?;
    if cut || !meta.is_file() || meta.uid() != uid || (meta.mode() & 0o022) != 0 {
        return None;
    }
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    let (ctime_pair, sha) = text.split_once(' ')?;
    let (ct, ct_ns) = ctime_pair.split_once(':')?;
    if ct.parse::<i64>().ok()? != key.ctime || ct_ns.parse::<i64>().ok()? != key.ctime_nsec {
        return None;
    }
    if sha.len() != 64 || !sha.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return None;
    }
    Some(sha.to_owned())
}

fn write_cached_exe_sha256(path: &Path, key: ExeMetaKey, sha: &str) {
    let body = format!("{}:{} {sha}\n", key.ctime, key.ctime_nsec);
    let _ = fleetd_infra::fs::replace_unsynced(
        path,
        body.as_bytes(),
        fleetd_infra::fs::ReplaceOptions { mode: 0o600 },
    );
}

fn cached_file_sha256(path: &Path) -> Result<String, String> {
    let key = exe_meta_key(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let Some(key) = key else {
        return fleetd_infra::crypto::sha256_file(path).map_err(|e| format!("{}: {e}", path.display()));
    };
    let uid = fleetd_infra::peer::effective_uid();
    let cache_path = exe_sha256_cache_path(uid, key);
    if let Some(sha) = read_cached_exe_sha256(&cache_path, uid, key) {
        return Ok(sha);
    }
    let sha = fleetd_infra::crypto::sha256_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if exe_meta_key(path).ok().flatten() == Some(key) {
        write_cached_exe_sha256(&cache_path, key, &sha);
    }
    Ok(sha)
}

fn self_exe_sha256() -> Result<String, String> {
    use std::sync::OnceLock;

    static CACHED: OnceLock<(ExeMetaKey, String)> = OnceLock::new();
    let path = Path::new("/proc/self/exe");
    let key = exe_meta_key(path).map_err(|e| format!("/proc/self/exe: {e}"))?;
    if let (Some(key), Some((cached_key, sha))) = (key, CACHED.get()) {
        if *cached_key == key {
            return Ok(sha.clone());
        }
    }
    let sha = cached_file_sha256(path)?;
    if let Some(key) = key {
        let _ = CACHED.set((key, sha.clone()));
    }
    Ok(sha)
}

/// This process's own release: its binary's path, the sha256 of the image that runs (`/proc/self/exe`, whatever the path
/// holds now), its working directory and its words.
fn previous_release() -> Result<Previous, String> {
    let exe = std::fs::read_link("/proc/self/exe").map_err(|e| format!("/proc/self/exe: {e}"))?;
    if exe.to_string_lossy().ends_with(" (deleted)") {
        return Err(format!("{} is gone from its path", exe.display()));
    }
    let sha256 = self_exe_sha256()?;
    let cwd = std::env::current_dir().map_err(|e| format!("the working directory: {e}"))?;
    Ok(Previous { exe, sha256, cwd, args: fleetd_infra::argv::process_args() })
}

/// Whether `replaced`, the front this start replaces, lets the store go before the socket: it says so itself
/// (`FLEETD_HANDOVER_STORE_FIRST`, taken out of the environment); one left there by an earlier handover names another.
#[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
pub fn store_first(replaced: Option<&Replaced>) -> bool {
    let said = std::env::var(STORE_FIRST_ENV).ok().zip(replaced).is_some_and(|(v, r)| v == format!("{}:{}", r.pid, r.start));
    std::env::remove_var(STORE_FIRST_ENV);
    said
}

/// The front a next front replaces (`FLEETD_HANDOVER_FROM`, taken out of the environment).
pub struct Replaced {
    pid: u32,
    start: i64,
}

impl Replaced {
    #[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
    pub fn take() -> Option<Replaced> {
        let raw = std::env::var(FROM_ENV).ok();
        std::env::remove_var(FROM_ENV);
        let (pid, start) = raw?.split_once(':').and_then(|(p, s)| Some((p.parse().ok()?, s.parse().ok()?)))?;
        Some(Replaced { pid, start })
    }

    /// Past [`store_wait`] the front this one replaces still runs, so it is past its drain and its exit tail: stuck. End
    /// it (its exit lets the store go) and say so. -> whether it was ended.
    pub fn end_stuck(&self) -> bool {
        let ended = fleetd_infra::proc::kill_if_same(self.pid, self.start);
        if ended {
            eprintln!(
                "fleetd: start: the front this one replaces (pid {}) still holds the identity store past its drain and exit; it is ended",
                self.pid
            );
        }
        ended
    }
}

/// The store wait an ungated start was given (`FLEETD_HANDOVER_STORE_WAIT_S`, taken out of the environment).
#[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
pub fn fallback_store_wait() -> Option<Duration> {
    let raw = std::env::var(STORE_WAIT_ENV).ok();
    std::env::remove_var(STORE_WAIT_ENV);
    raw?.parse::<f64>().ok().filter(|s| *s > 0.0).and_then(|s| Duration::try_from_secs_f64(s).ok())
}

/// What a next front needs to run the release it replaced in its own place: that release, and the held socket.
pub struct Fallback {
    previous: Previous,
    held: std::os::fd::OwnedFd,
}

impl Fallback {
    /// Taken at a gated start, before the socket is adopted: the release named in the environment (taken out of it) and a
    /// copy of descriptor 3. None when no release was named or the socket cannot be held.
    #[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
    pub fn take() -> Option<Fallback> {
        let read = |key: &str| {
            let v = std::env::var_os(key).filter(|v| !v.is_empty());
            std::env::remove_var(key);
            v
        };
        let (exe, sha256, cwd) = (read(PREVIOUS_ENV), read(PREVIOUS_SHA256_ENV), read(PREVIOUS_CWD_ENV));
        let args = read(PREVIOUS_ARGS_ENV);
        let sha256 = sha256?.into_string().ok()?;
        let args = args
            .and_then(|v| serde_json::from_str::<std::collections::BTreeMap<String, Vec<String>>>(v.to_str()?).ok()?.remove(&sha256))
            .unwrap_or_default();
        let previous = Previous { exe: PathBuf::from(exe?), sha256, cwd: PathBuf::from(cwd?), args };
        match fleetd_infra::accept::hold_listen_fd() {
            Ok(held) => Some(Fallback { previous, held }),
            Err(e) => {
                eprintln!("fleetd: start: the held socket cannot be kept for a fallback: {e}");
                None
            }
        }
    }

    /// This start failed once its gate opened, so it alone holds the socket: verify the release it replaced (its binary
    /// still at its path, with the sha256 of the image that served) and run it in this process's place, on the held
    /// socket, waiting up to `store_wait` for the identity store. Returns only why it could not.
    pub fn run_previous(self, why: &str, store_wait: Duration) -> String {
        let Previous { exe, sha256, cwd, args } = &self.previous;
        match cached_file_sha256(exe) {
            Ok(found) if found == *sha256 => {}
            Ok(found) => return format!("{} is not the release that served (sha256 {found}, not {sha256})", exe.display()),
            Err(e) => return e,
        }
        eprintln!(
            "fleetd: start: {why}, after the gate opened; falls back to the previous release {} (sha256 {sha256} verified)",
            exe.display()
        );
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .current_dir(cwd)
            .env_remove(ACCEPT_GATE_ENV)
            .env("LISTEN_PID", std::process::id().to_string())
            .env("LISTEN_FDS", "1")
            .env(STORE_WAIT_ENV, format!("{:.3}", store_wait.as_secs_f64()));
        for key in HANDOVER_ENVS.iter().filter(|k| **k != STORE_WAIT_ENV) {
            cmd.env_remove(key);
        }
        #[cfg(debug_assertions)]
        cmd.env_remove(FAIL_AFTER_GO_ENV).env_remove(HOLD_AFTER_GO_RELEASE_ENV);
        let e = fleetd_infra::accept::exec_holding(&mut cmd, &self.held);
        format!("the previous release {} did not run: {e}", exe.display())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LIVE: &str = "[Unit]\nDescription=fleetd\nRequires=fleet-fleetd.socket\n\n[Service]\nType=simple\n\
        WorkingDirectory=/est/releases/abc\nEnvironment=FLEET_HOME=/home/u/.fleet\n\
        ExecStart=/usr/bin/env -u FLEET_RULES_DIR -u FLEETD_STATE_ROOT /est/releases/def/bin/fleetd\nRestart=on-failure\n\n\
        [Install]\nWantedBy=default.target\n";

    #[test]
    fn the_next_front_is_the_units_exec_start_and_working_directory() {
        let next = next_front_from_units(&[LIVE.to_owned()]).unwrap();
        assert_eq!(next.cwd, Some(PathBuf::from("/est/releases/abc")));
        assert_eq!(
            next.argv,
            ["/usr/bin/env", "-u", "FLEET_RULES_DIR", "-u", "FLEETD_STATE_ROOT", "/est/releases/def/bin/fleetd"]
        );
        assert_eq!(next.env, Ok(UnitEnv { set: vec![("FLEET_HOME".into(), "/home/u/.fleet".into())], unset: vec![] }));
    }

    #[test]
    fn the_next_front_takes_the_units_environment_in_the_managers_order() {
        let alloc = "[Service]\nEnvironment=LD_PRELOAD=/usr/lib/libjemalloc.so.2\n\
            Environment=MALLOC_CONF=dirty_decay_ms:5000,prof:true,prof_prefix:/w/jeprof \"SPACED=a b\" PRICE=$5 PCT=100%%\n\
            UnsetEnvironment=FLEET_RULES_DIR\n";
        let next = next_front_from_units(&[LIVE.to_owned(), alloc.to_owned()]).unwrap();
        let env = next.env.unwrap();
        assert_eq!(
            env.set,
            [
                ("FLEET_HOME", "/home/u/.fleet"),
                ("LD_PRELOAD", "/usr/lib/libjemalloc.so.2"),
                ("MALLOC_CONF", "dirty_decay_ms:5000,prof:true,prof_prefix:/w/jeprof"),
                ("SPACED", "a b"),
                ("PRICE", "$5"),
                ("PCT", "100%"),
            ]
            .map(|(k, v)| (k.to_owned(), v.to_owned()))
        );
        assert_eq!(env.unset, ["FLEET_RULES_DIR"]);
        let reset = "[Service]\nEnvironment=\nEnvironment=FLEET_HOME=/other\nEnvironment=FLEET_HOME=/last\n";
        let env = next_front_from_units(&[LIVE.to_owned(), alloc.to_owned(), reset.to_owned()]).unwrap().env.unwrap();
        assert_eq!(env.set, [("FLEET_HOME".to_owned(), "/last".to_owned())], "an empty Environment= clears those before it");
    }

    /// What a reload cannot apply as the manager would leaves the next front this front's environment, and says why; the
    /// reload itself still goes ahead.
    #[test]
    fn an_environment_a_reload_cannot_apply_keeps_the_inherited_one() {
        for bad in ["EnvironmentFile=/etc/front.env", "Environment=NOT-A-NAME=1", "Environment=BARE", "Environment=A=%i", "UnsetEnvironment=A=1"] {
            let next = next_front_from_units(&[format!("[Service]\nExecStart=/bin/x\n{bad}\n")]).unwrap();
            assert!(next.env.is_err(), "{bad}: {:?}", next.env);
            assert_eq!(next.argv, ["/bin/x"], "{bad}");
        }
        let cleared = next_front_from_units(&["[Service]\nExecStart=/bin/x\nEnvironmentFile=/e\nEnvironmentFile=\n".to_owned()]).unwrap();
        assert_eq!(cleared.env, Ok(UnitEnv::default()), "an empty EnvironmentFile= clears the files before it");
    }

    #[test]
    fn environment_diagnostics_do_not_echo_unit_values() {
        for (directive, value, private) in [
            ("Environment", "BAD-NAME=synthetic-private-marker", "synthetic-private-marker"),
            ("UnsetEnvironment", "KEY=synthetic-private-marker", "synthetic-private-marker"),
            ("Environment", r"KEY=\λ", "λ"),
            ("EnvironmentFile", "/synthetic-private-marker.env", "synthetic-private-marker"),
        ] {
            let unit = format!("[Service]\nExecStart=/bin/x\n{directive}={value}\n");
            let why = next_front_from_units(&[unit]).unwrap().env.unwrap_err();
            assert!(why.contains(directive));
            assert!(!why.contains(private), "diagnostic echoed a unit value");
        }
    }

    #[test]
    fn a_drop_in_that_clears_exec_start_names_the_next_release() {
        let drop_in = "[Service]\nWorkingDirectory=/est/releases/ghi\nExecStart=\nExecStart=/est/releases/ghi/bin/fleetd\n";
        let next = next_front_from_units(&[LIVE.to_owned(), drop_in.to_owned()]).unwrap();
        assert_eq!(next.argv, ["/est/releases/ghi/bin/fleetd"]);
        assert_eq!(next.cwd, Some(PathBuf::from("/est/releases/ghi")));
    }

    #[test]
    fn a_command_this_front_cannot_run_as_the_manager_would_is_refused() {
        for bad in ["ExecStart=/bin/x %i", "ExecStart=/bin/x $HOME", "ExecStart=@/bin/x y", "ExecStart=x", "ExecStart=/bin/x 'open"] {
            assert!(next_front_from_units(&[format!("[Service]\n{bad}\n")]).is_err(), "{bad}");
        }
        assert!(next_front_from_units(&["[Unit]\nExecStart=/bin/x\n".to_owned()]).is_err(), "outside [Service]");
        let ok = next_front_from_units(&["[Service]\nExecStart=-/bin/x 100%% \"a b\" $$\n".to_owned()]).unwrap();
        assert_eq!(ok.argv, ["/bin/x", "100%", "a b", "$"]);
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn store_wait_saturates_without_panic_on_max_duration() {
        assert_eq!(store_wait(Duration::MAX), Duration::MAX);
    }

    #[test]
    fn cached_file_sha256_caches_invalidates_and_fails_closed() {
        let uid = fleetd_infra::peer::effective_uid();
        let nonce = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fleetd-handover-sha-test-{}-{nonce}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("fake-fleetd");
        std::fs::write(&file, b"release-v1").unwrap();

        let expected_v1 = fleetd_infra::crypto::sha256_hex(b"release-v1");
        let got_v1 = cached_file_sha256(&file).unwrap();
        assert_eq!(got_v1, expected_v1);

        let key_v1 = exe_meta_key(&file).unwrap().unwrap();
        let cache_v1 = exe_sha256_cache_path(uid, key_v1);
        assert!(cache_v1.is_file(), "sidecar cache should be created");
        assert_eq!(cached_file_sha256(&file).unwrap(), expected_v1);

        // Corrupt sidecar -> must fail closed and recompute cleanly.
        std::fs::write(&cache_v1, b"bad-ctime not-a-sha\n").unwrap();
        assert_eq!(cached_file_sha256(&file).unwrap(), expected_v1);

        // Symlink sidecar -> must fail closed (O_NOFOLLOW) and still compute the real digest.
        let decoy = dir.join("decoy");
        std::fs::write(&decoy, format!("{}:{} {}\n", key_v1.ctime, key_v1.ctime_nsec, "0".repeat(64))).unwrap();
        std::fs::remove_file(&cache_v1).unwrap();
        std::os::unix::fs::symlink(&decoy, &cache_v1).unwrap();
        assert_eq!(cached_file_sha256(&file).unwrap(), expected_v1);

        // Replaced binary -> new inode/len invalidates cache.
        std::fs::write(&file, b"release-v2-longer").unwrap();
        let expected_v2 = fleetd_infra::crypto::sha256_hex(b"release-v2-longer");
        let key_v2 = exe_meta_key(&file).unwrap().unwrap();
        let cache_v2 = exe_sha256_cache_path(uid, key_v2);
        assert_eq!(cached_file_sha256(&file).unwrap(), expected_v2);

        let _ = std::fs::remove_file(&cache_v1);
        let _ = std::fs::remove_file(&cache_v2);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
