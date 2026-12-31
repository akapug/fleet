//! The follower's host layer: where the tick runs a program, the real host's process and command bodies, and the systemd-run wake commands.

use super::{front_reading, unit_base, wake_unit_prefix, ReleaseFollowerSettings};
use crate::release_follow_watch;
use crate::releaselag::FollowFact;
use fleetd_infra::fs::InheritedLock;
use serde::Deserialize;
use std::path::{Path, PathBuf};

/// The follower timer's period (OnUnitActiveSec in [`render_units`]): one tick of the release-lag page's own wait.
pub const TICK_S: u64 = 300;
const FETCH_LIMIT_S: u64 = 60;

/// The `systemd-run` command that schedules a one-shot wake of the follower `delay_s` seconds from now.
pub fn wake_argv(delay_s: u64, unit: &str) -> Vec<String> {
    let follower = unit.split_once("-wake-").map_or(unit, |(follower, _)| follower);
    [
        "systemd-run", "--user", "--quiet", "--collect",
        "--slice=fleet.slice",
        &format!("--unit={unit}"),
        &format!("--on-active={delay_s}s"),
        "--timer-property=AccuracySec=1s",
        "--",
        "systemctl", "--user", "start", "--no-block", &format!("{follower}.service"),
    ].map(str::to_owned).to_vec()
}

/// The `systemd-run` command of a unit that waits for fab job `job` and then starts the follower: a build the tick left
/// running costs the cure no wait for the timer. Only a build that succeeded wakes it, so a wait that cannot attach never
/// makes a loop of ticks; the timer's next tick reads that. One unit a job, whose name a second tick finds taken.
pub fn wake_when_built_argv(channel: &str, job: &str) -> Vec<String> {
    [
        "systemd-run", "--user", "--quiet", "--collect",
        "--slice=fleet.slice",
        &format!("--unit={}-{job}", wake_unit_prefix(channel)),
        "--property=RuntimeMaxSec=7200",
        // The follower's own PATH: a transient unit expands no %h.
        "--setenv=PATH",
        "--",
        "sh", "-c", "fab job wait \"$1\" >/dev/null && exec systemctl --user start --no-block \"$2\"", "sh", job, &format!("{}.service", unit_base(channel)),
    ].map(str::to_owned).to_vec()
}

/// Where the tick runs a program: the real host, or a test's.
pub trait Host {
    /// Run argv in cwd; its exit code (-1 when it could not start) and its stdout and stderr together.
    fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String);
    /// A managing command whose writes must stay serialized if this tick dies.
    fn run_fenced(&mut self, _argv: &[String], _cwd: &Path, _lock: &InheritedLock) -> (i32, String) {
        (-1, "this host does not support fenced activation".to_owned())
    }
    /// [`Host::run`], killed past `limit_s` when that is sooner than the host's own bound.
    fn run_within(&mut self, argv: &[String], cwd: &Path, _limit_s: u64) -> (i32, String) { self.run(argv, cwd) }
    /// [`Host::run_fenced`], killed past `limit_s` when that is sooner than the host's own bound.
    fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock, _limit_s: u64) -> (i32, String) {
        self.run_fenced(argv, cwd, lock)
    }
    fn sleep(&mut self, secs: u64);
    /// Deliver a keyed machine DM to a known recipient. Neither release timer runs as a seat.
    fn page_lag(&mut self, _recipient: &str, _text: &str, _key: &str) -> Result<(), String> {
        Err("this host cannot deliver release-lag pages".to_owned())
    }
    /// Post a keyed machine notice into a chat room (e.g. a timer's failed first run to its author in the project's room).
    fn post_room(&mut self, _room: &str, _text: &str, _key: &str) -> Result<(), String> {
        Err("this host cannot post room notices".to_owned())
    }
    /// The serving front's `ops.stats` data over its socket (release_follow_watch::dial_stats); a host that dials no front answers none.
    fn front_stats(&mut self, _sock: &Path) -> Result<serde_json::Value, String> { Err("this host dials no front".to_owned()) }
    /// The host's load5 a core, or None unread (which holds a health sample, never breaches on it).
    fn load_ratio(&mut self) -> Option<f64> { None }
    /// Optional synthetic elapsed seconds counter added to [`TickClock::now`] (default: none).
    fn elapsed_clock(&self) -> Option<std::sync::Arc<std::sync::atomic::AtomicU64>> {
        None
    }

    // The front's process, which only a real host reads from /proc: no default bodies. A default here answered a fixture's
    // made-up pid from whatever process of the box held it (land gate job_a25a8b4627b265eaf9703a8f). A host with no front
    // process says so with [`front_process!`](crate::front_process).
    /// Prove the ready record and running image belong to the same process incarnation.
    fn front_ready(&mut self, phase: &Path, pid: u32, exe: &Path) -> Result<(i64, String), String>;
    /// A PID reuse or reboot is not the old process. An unread live PID is not proof of drain.
    fn front_gone(&mut self, pid: u32, start_ticks: i64, boot: &str) -> Result<bool, String>;
    /// The sha256 of the image process `pid` runs.
    fn running_image(&mut self, pid: u32) -> Result<String, String>;
    /// The executable process `pid` runs, or None when it does not read.
    fn exe_of(&mut self, pid: u32) -> Option<PathBuf>;

    /// Schedule a best-effort one-shot wake of the follower `delay_s` seconds from now.
    /// Returns `Ok(true)` when scheduled, `Ok(false)` when this host does not schedule wakes, or `Err` on failure.
    fn schedule_wake(&mut self, _delay_s: u64, _unit: &str) -> Result<bool, String> {
        Ok(false)
    }
    /// Start the follower once when fab job `job` has succeeded; the same answers as [`Host::schedule_wake`].
    fn wake_when_built(&mut self, _channel: &str, _job: &str) -> Result<bool, String> { Ok(false) }
}

/// A [`Host`]'s four readings of the front's process, for a host that is not the box: `none` answers that no such process
/// reads, a field name answers as that inner host does.
#[doc(hidden)]
#[macro_export]
macro_rules! front_process {
    (none) => {
        fn front_ready(&mut self, _: &std::path::Path, pid: u32, _: &std::path::Path) -> Result<(i64, String), String> { Err(format!("this host runs no pid {pid}")) }
        fn front_gone(&mut self, pid: u32, _: i64, _: &str) -> Result<bool, String> { Err(format!("this host runs no pid {pid}")) }
        fn running_image(&mut self, pid: u32) -> Result<String, String> { Err(format!("this host runs no pid {pid}")) }
        fn exe_of(&mut self, _: u32) -> Option<std::path::PathBuf> { None }
    };
    ($inner:ident) => {
        fn front_ready(&mut self, phase: &std::path::Path, pid: u32, exe: &std::path::Path) -> Result<(i64, String), String> { self.$inner.front_ready(phase, pid, exe) }
        fn front_gone(&mut self, pid: u32, start: i64, boot: &str) -> Result<bool, String> { self.$inner.front_gone(pid, start, boot) }
        fn running_image(&mut self, pid: u32) -> Result<String, String> { self.$inner.running_image(pid) }
        fn exe_of(&mut self, pid: u32) -> Option<std::path::PathBuf> { self.$inner.exe_of(pid) }
    };
}

/// The executable the front unit's main process runs: the process proof of which release serves (a drop-in's text is
/// not proof; scripts/front-swap can exit nonzero while the candidate serves).
fn serving_exe(host: &mut dyn Host, s: &ReleaseFollowerSettings, cwd: &Path) -> Result<PathBuf, String> {
    // /proc/<pid>/exe can read unreadable for a moment right after a handover (the process exit and systemd's restart are
    // apart by far less than a tick): a real swap must not be refused on one transient unread, so ask again twice.
    let (pid, _) = front_reading(host, &s.front_unit, cwd)?;
    for attempt in 0..3 {
        if let Some(exe) = host.exe_of(pid) { return Ok(exe); }
        if attempt < 2 { host.sleep(1); }
    }
    Err(format!("the executable of the front's main pid {pid} did not read"))
}

/// Whether two paths name one file (both resolved when they resolve).
pub(super) fn same_file(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) { (Ok(x), Ok(y)) => x == y, _ => a == b }
}

/// Whether the front's main process runs `release`'s fleetd.
pub(super) fn serves(host: &mut dyn Host, s: &ReleaseFollowerSettings, release: &str, cwd: &Path) -> Result<bool, String> {
    serving_exe(host, s, cwd).map(|exe| same_file(&exe, &s.estate_root.join("releases").join(release).join("bin/fleetd")))
}

fn boot_id() -> Result<String, String> {
    let bytes = fleetd_infra::fs::read_regular(Path::new("/proc/sys/kernel/random/boot_id"))
        .map_err(|e| format!("boot identity: {e}"))?;
    let text = std::str::from_utf8(&bytes).map_err(|e| format!("boot identity: {e}"))?;
    if text.trim().is_empty() { return Err("empty boot identity".to_owned()); }
    Ok(text.trim().to_owned())
}

/// The front's release-lag delivery service: recipient, sealed ask, idempotency key.
pub type LagPageFn<'a> = &'a dyn Fn(&str, &str, &str) -> Result<(), String>;

/// The host's processes, each held to `timeout_s` (killed past it: a hung fab or git never holds the follow lock forever).
pub struct RealHost<'a> { pub timeout_s: u64, pub lag_page: LagPageFn<'a> }

impl Host for RealHost<'_> {
    fn page_lag(&mut self, recipient: &str, text: &str, key: &str) -> Result<(), String> {
        (self.lag_page)(recipient, text, key)
    }
    fn run(&mut self, argv: &[String], cwd: &Path) -> (i32, String) {
        self.run_command(argv, cwd, None, self.timeout_s)
    }
    fn run_within(&mut self, argv: &[String], cwd: &Path, limit_s: u64) -> (i32, String) {
        self.run_command(argv, cwd, None, limit_s.min(self.timeout_s))
    }
    fn run_fenced(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock) -> (i32, String) {
        self.run_command(argv, cwd, Some(lock), self.timeout_s)
    }
    fn run_fenced_within(&mut self, argv: &[String], cwd: &Path, lock: &InheritedLock, limit_s: u64) -> (i32, String) {
        self.run_command(argv, cwd, Some(lock), limit_s.min(self.timeout_s))
    }
    fn sleep(&mut self, secs: u64) { std::thread::sleep(std::time::Duration::from_secs(secs)); }
    fn front_stats(&mut self, sock: &Path) -> Result<serde_json::Value, String> { release_follow_watch::dial_stats(sock, 10) }
    fn load_ratio(&mut self) -> Option<f64> {
        let read = |p: &str| fleetd_infra::fs::read_regular(Path::new(p)).ok().and_then(|b| String::from_utf8(b).ok());
        release_follow_watch::load_ratio(&read("/proc/loadavg")?, &read("/proc/stat")?)
    }
    fn front_ready(&mut self, phase: &Path, pid: u32, exe: &Path) -> Result<(i64, String), String> {
        use std::os::unix::fs::MetadataExt;
        #[derive(Deserialize)]
        struct Ready { pid: u32, start_ticks: i64, boot_id: String, phase: String }
        let start = fleetd_infra::proc::process_starttime(pid).ok_or_else(|| format!("pid {pid} has no readable start tick"))?;
        let boot = boot_id()?;
        let record: Ready = serde_json::from_slice(&fleetd_infra::fs::read_regular(phase).map_err(|e| format!("{}: {e}", phase.display()))?)
            .map_err(|e| format!("{}: {e}", phase.display()))?;
        let running = std::fs::metadata(format!("/proc/{pid}/exe")).map_err(|e| format!("pid {pid} executable: {e}"))?;
        let wanted = std::fs::metadata(exe).map_err(|e| format!("{}: {e}", exe.display()))?;
        if record.pid != pid || record.start_ticks != start || record.boot_id != boot || record.phase != "ready"
            || (running.dev(), running.ino()) != (wanted.dev(), wanted.ino())
            || fleetd_infra::proc::process_starttime(pid) != Some(start)
        {
            return Err(format!("pid {pid} is not a ready instance of {}", exe.display()));
        }
        Ok((start, boot))
    }

    fn front_gone(&mut self, pid: u32, start_ticks: i64, boot: &str) -> Result<bool, String> {
        if boot_id()? != boot { return Ok(true); }
        match fleetd_infra::proc::process_starttime(pid) {
            Some(start) => Ok(start != start_ticks),
            None => match std::fs::symlink_metadata(format!("/proc/{pid}")) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(true),
                _ => Err(format!("cannot establish whether pid {pid} drained")),
            },
        }
    }

    fn running_image(&mut self, pid: u32) -> Result<String, String> {
        fleetd_infra::crypto::sha256_file(Path::new(&format!("/proc/{pid}/exe"))).map_err(|e| format!("pid {pid} image: {e}"))
    }

    fn exe_of(&mut self, pid: u32) -> Option<PathBuf> {
        std::fs::read_link(format!("/proc/{pid}/exe")).ok()
    }
    fn schedule_wake(&mut self, delay_s: u64, unit: &str) -> Result<bool, String> {
        let argv = wake_argv(delay_s, unit);
        let cwd = std::env::temp_dir();
        let (code, out) = self.run_command(&argv, &cwd, None, 5);
        if code == 0 {
            Ok(true)
        } else {
            Err(format!("systemd-run exit {code}: {}", out.trim()))
        }
    }
    fn wake_when_built(&mut self, channel: &str, job: &str) -> Result<bool, String> {
        let (code, out) = self.run_command(&wake_when_built_argv(channel, job), &std::env::temp_dir(), None, 5);
        // An earlier tick's wait for the same job still runs.
        if code == 0 || out.contains("already loaded") { Ok(true) } else { Err(format!("systemd-run exit {code}: {}", out.trim())) }
    }
}

impl RealHost<'_> {
    pub(super) fn run_command(&self, argv: &[String], cwd: &Path, lock: Option<&InheritedLock>, limit_s: u64) -> (i32, String) {
        use std::io::Read;
        // `env NAME=VALUE ... PROG` unwraps to one exec of PROG with the assignments set: env(1) would
        // exec the same image after a second execve (fleetd_infra::child::env_exec).
        let (at, env_pairs) = fleetd_infra::child::env_exec(argv).unwrap_or((0, Vec::new()));
        let Some((first, rest)) = argv.get(at..).and_then(|a| a.split_first()) else { return (-1, "empty argv".to_owned()) };
        let mut command = std::process::Command::new(first);
        for (k, v) in &env_pairs {
            command.env(k, v);
        }
        // A group of its own, so the bound ends what the command started with it.
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
        command.args(rest).current_dir(cwd).stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
        let child = match lock { Some(lock) => lock.spawn_holding(command), None => command.spawn() };
        let mut child = match child {
            Ok(c) => c,
            Err(e) => return (-1, format!("{first}: {e}")),
        };
        let prog = std::path::Path::new(first).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| first.clone());
        let drain = |r: Option<Box<dyn Read + Send>>, tag: &str| {
            let said = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
            let into = said.clone();
            let name = format!("release-cmd-{tag}:{prog}");
            let reader = std::thread::spawn(move || {
                fleetd_infra::dutyio::fold(&name, move || {
                    let (Some(mut r), mut buf) = (r, [0u8; 8192]) else { return };
                    loop {
                        match r.read(&mut buf) {
                            Ok(0) => return,
                            Ok(k) => into.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&buf[..k]),
                            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                            Err(_) => return,
                        }
                    }
                });
            });
            (said, reader)
        };
        let out = drain(child.stdout.take().map(|r| Box::new(r) as Box<dyn Read + Send>), "out");
        let err = drain(child.stderr.take().map(|r| Box::new(r) as Box<dyn Read + Send>), "err");
        let deadline = std::time::Instant::now() + fleetd_infra::time::safe_duration_secs(limit_s as f64);
        // The leader is reaped last: until then its pid names its group and nothing else.
        let ended = loop {
            match fleetd_infra::child::exited_unreaped(&mut child) {
                Ok(false) if std::time::Instant::now() < deadline => std::thread::sleep(std::time::Duration::from_millis(200)),
                ended => break ended,
            }
        };
        let drained = |until: std::time::Instant| loop {
            if out.1.is_finished() && err.1.is_finished() { break true; }
            if std::time::Instant::now() >= until { break false; }
            std::thread::sleep(std::time::Duration::from_millis(5));
        };
        // What the command left may still write, inside the same bound. Then it ends with the command: a member that lived on
        // held the pipes, or follow.lock with no pipe, and every later tick found the lock taken.
        let closed = matches!(ended, Ok(true)) && drained(deadline);
        if !closed || lock.is_some() {
            let _ = fleetd_infra::isolation::kill_process_group(child.id());
            drained(std::time::Instant::now() + std::time::Duration::from_secs(1));
        }
        let status = child.wait();
        let code = match ended { Ok(true) => status.ok().and_then(|st| st.code()).unwrap_or(-1), Ok(false) => -2, Err(_) => -1 };
        let said = |b: &std::sync::Mutex<Vec<u8>>| String::from_utf8_lossy(&b.lock().unwrap_or_else(|e| e.into_inner())).into_owned();
        let text = said(&out.0) + &said(&err.0);
        if code == -2 { return (-2, format!("{first}: killed past its {limit_s} s bound; said: {text}")); }
        (code, text)
    }
}

pub(super) fn argv(words: &[&str]) -> Vec<String> { words.iter().map(|w| (*w).to_owned()).collect() }

pub(super) fn ok(host: &mut dyn Host, words: &[&str], cwd: &Path) -> Result<String, String> {
    command_result(words, host.run(&argv(words), cwd))
}

pub(super) fn fenced(host: &mut dyn Host, lock: &InheritedLock, words: &[&str], cwd: &Path) -> Result<String, String> {
    command_result(words, host.run_fenced(&argv(words), cwd, lock))
}

pub(super) fn command_result(words: &[&str], (code, out): (i32, String)) -> Result<String, String> {
    if code == 0 { Ok(out) } else { Err(format!("{} exit {code}: {}", words.join(" "), out.trim().chars().rev().take(400).collect::<String>().chars().rev().collect::<String>())) }
}

/// Ask once more after a timeout, or when another fetch beat this one to the ref, before deciding from main. Only the command, exit code and classified
/// failure go to the pager: the local diagnostic can include a private remote URL.
pub(super) fn fetch_main(host: &mut dyn Host, repo: &Path, fact: &mut FollowFact) -> Result<(), String> {
    let path = repo.display().to_string();
    let fetch = ["git", "-C", &path, "fetch", "-q", "origin", "main"];
    let args = argv(&fetch);
    let timed_out = |code: i32, output: &str| {
        let lower = output.to_ascii_lowercase();
        code == -2 || lower.contains("timed out") || lower.contains("timeout")
    };
    let (mut code, mut output) = host.run_within(&args, repo, FETCH_LIMIT_S);
    let beaten = code != 0 && (output.contains("incorrect old value provided") || output.contains("cannot lock ref"));
    let retry = code != 0 && timed_out(code, &output);
    if retry || beaten { (code, output) = host.run_within(&args, repo, FETCH_LIMIT_S); }
    if code != 0 {
        let failure = if timed_out(code, &output) { "timed out" } else { "failed" };
        let again = if retry { " after one timeout retry" } else if beaten { " after another fetch beat it to the ref once" } else { "" };
        *fact = FollowFact::Other { name: "error".into(), why: Some(format!(
            "git fetch -q origin main exit {code}: {failure}{again}; lag uses cached origin/main")) };
    }
    command_result(&fetch, (code, output)).map(|_| ())
}

pub(crate) fn git(host: &mut dyn Host, repo: &Path, words: &[&str]) -> Result<String, String> {
    let mut all = vec!["env", "GIT_CONFIG_GLOBAL=/dev/null", "git", "-C"];
    let r = repo.display().to_string();
    all.push(&r);
    all.extend_from_slice(words);
    ok(host, &all, repo).map(|s| s.trim().to_owned())
}

pub(super) fn unit_prop(host: &mut dyn Host, unit: &str, prop: &str, cwd: &Path) -> String {
    match ok(host, &["systemctl", "--user", "show", "--value", "-p", prop, unit], cwd) { Ok(v) => v.trim().to_owned(), Err(e) => format!("unread: {e}") }
}
