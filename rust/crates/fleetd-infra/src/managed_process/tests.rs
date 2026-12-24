use super::*;
use crate::signals::ControlSignals;
use std::fs;
use std::os::unix::net::UnixDatagram;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const PREFIX: &str = "managed_process::tests::";
const READY_SOCK_ENV: &str = "MANAGED_PROCESS_READY_SOCK";
const READY_SOCK_NAME: &str = "ready.sock";

struct ScratchDir(PathBuf);

impl ScratchDir {
    fn new(label: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "managed-{label}-{}-{seq}-{nonce}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn recv_ready(ready: &UnixDatagram) -> io::Result<u8> {
    let mut byte = [0u8; 1];
    loop {
        match ready.recv(&mut byte) {
            Ok(1) => return Ok(byte[0]),
            Ok(n) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("expected 1 ready byte, got {n}"),
                ));
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(err) => return Err(err),
        }
    }
}

fn fixture_args(name: &str) -> [OsString; 3] {
    [
        "--ignored".into(),
        "--exact".into(),
        format!("{PREFIX}{name}").into(),
    ]
}

fn spawn_fixture(name: &str) -> ManagedProcess {
    ManagedProcess::spawn(&std::env::current_exe().unwrap(), &fixture_args(name)).unwrap()
}

fn after(ms: u64) -> Deadline {
    Deadline::after(Duration::from_millis(ms)).unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn unsupported_group_signal_is_reported_before_exec() {
    let error = ManagedProcess::spawn_with_group_probe(
        Path::new("/proc/self/fd/managed-process-missing"),
        &[],
        |_| Err(io::Error::from_raw_os_error(libc::EINVAL)),
    )
    .err()
    .expect("an unsupported group probe must stop launch");
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
    assert!(error.to_string().contains("pidfd process-group signaling"));
    assert!(error.to_string().contains("Linux 6.9+"));
}

#[test]
fn immediate_exit_is_reaped_and_wait_is_repeatable() {
    let mut child = spawn_fixture("fixture_exit");
    let first = child.wait(after(3_000), after(4_000)).unwrap();
    assert!(matches!(first, Outcome::Exited(s) if s.code() == Some(23)));
    assert_eq!(child.wait(after(0), after(10)).unwrap(), first);
    assert_eq!(
        child.try_reap_again().unwrap_err().raw_os_error(),
        Some(libc::ECHILD)
    );
    assert!(!child.group_alive().unwrap());
}

#[test]
fn timeout_terms_then_kills_and_reaps_only_the_owned_group() {
    let mut first = spawn_fixture("fixture_sleep");
    let mut other = spawn_fixture("fixture_sleep");
    let result = first.wait(after(50), after(3_000)).unwrap();
    assert!(matches!(result, Outcome::TimedOut(s) if s.signal() == Some(libc::SIGTERM)));
    assert!(other.group_alive().unwrap());
    assert!(
        matches!(other.wait(after(0), after(3_000)).unwrap(), Outcome::TimedOut(s) if s.signal() == Some(libc::SIGTERM))
    );
}

#[test]
fn deadline_terms_the_group_before_killing() {
    let mut child = spawn_fixture("fixture_term_exit");
    let result = child.wait(after(50), after(3_000)).unwrap();
    assert!(matches!(result, Outcome::TimedOut(s) if s.signal() == Some(libc::SIGTERM)));
}

#[test]
fn deadline_kills_a_term_ignoring_group() {
    let scratch = ScratchDir::new("term-ignore");
    let output = Command::new(std::env::current_exe().unwrap())
        .args(fixture_args("fixture_term_ignore_driver"))
        .current_dir(&scratch.0)
        .env(READY_SOCK_ENV, READY_SOCK_NAME)
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn child_does_not_inherit_blocked_daemon_controls() {
    thread::spawn(|| {
        let _controls = ControlSignals::block_before_threads().unwrap();
        let mut child = spawn_fixture("fixture_mask");
        assert!(matches!(child.wait(after(3_000), after(4_000)).unwrap(), Outcome::Exited(s) if s.success()));
        assert!(control_signals_blocked(true));
    })
    .join()
    .unwrap();
}

#[test]
fn bad_exec_does_not_produce_a_handle() {
    let Err(error) = ManagedProcess::spawn(Path::new("/dev/null/managed-process-nonexistent"), &[])
    else {
        panic!("bad exec produced a handle");
    };
    assert_eq!(error.raw_os_error(), Some(libc::ENOTDIR));
    let Err(error) = ManagedProcess::spawn(Path::new("relative"), &[]) else {
        panic!("relative exec was accepted")
    };
    assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
}

#[cfg(target_os = "linux")]
#[test]
fn group_survives_leader_exit_but_must_disappear_before_success() {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let scratch = std::env::temp_dir().join(format!("managed-{}-{nonce}", std::process::id()));
    fs::create_dir(&scratch).unwrap();
    let output = Command::new(std::env::current_exe().unwrap())
        .args(fixture_args("fixture_subreaper"))
        .current_dir(&scratch)
        .output();
    fs::remove_dir_all(scratch).unwrap();
    let output = output.unwrap();
    assert!(
        output.status.success(),
        "{}\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}

#[test]
fn a_managed_child_does_not_write_into_the_parent_streams() {
    // The driver's streams are pipes; its managed child would inherit them.
    let output = Command::new(std::env::current_exe().unwrap())
        .args(fixture_args("fixture_noisy_child_driver"))
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stdout}\n{stderr}");
    assert!(stdout.contains("1 passed"), "driver did not run: {stdout}");
    assert!(!stdout.contains("managed-child-out"), "{stdout}");
    assert!(!stderr.contains("managed-child-err"), "{stderr}");
}

#[test]
#[ignore = "exec-only fixture"]
fn fixture_noisy_child_driver() {
    let args = [
        OsString::from("-c"),
        OsString::from("printf managed-child-out && printf managed-child-err >&2"),
    ];
    let mut child = ManagedProcess::spawn(Path::new("/bin/sh"), &args).unwrap();
    assert!(
        matches!(child.wait(after(3_000), after(4_000)).unwrap(), Outcome::Exited(s) if s.success())
    );
}

#[test]
fn refuses_automatic_sigchld_reaping() {
    let mut isolated = spawn_fixture("fixture_autoreap");
    // The ignored fixture changes its own disposition; the harness never does.
    assert!(
        matches!(isolated.wait(after(3_000), after(4_000)).unwrap(), Outcome::Exited(s) if s.success())
    );
}

#[test]
#[ignore = "exec-only fixture"]
fn fixture_exit() {
    std::process::exit(23);
}

#[test]
#[ignore = "exec-only fixture"]
fn fixture_term_exit() {
    thread::sleep(Duration::from_secs(8));
}

#[test]
#[ignore = "exec-only fixture"]
fn fixture_term_ignore_driver() {
    let ready_path = std::env::var_os(READY_SOCK_ENV).expect("ready socket env missing");
    let ready = UnixDatagram::bind(&ready_path).unwrap();
    ready
        .set_read_timeout(Some(Duration::from_secs(10)))
        .unwrap();
    let mut child = spawn_fixture("fixture_term_ignore");
    let signal = recv_ready(&ready).expect("term-ignoring fixture never signaled readiness");
    assert_eq!(signal, READY);
    let result = child.wait(after(50), after(900)).unwrap();
    assert!(
        matches!(result, Outcome::TimedOut(s) if s.signal() == Some(libc::SIGKILL)),
        "expected SIGKILL after TERM grace, got {result:?}"
    );
}

#[test]
#[ignore = "exec-only fixture"]
#[allow(unsafe_code)]
fn fixture_term_ignore() {
    // SAFETY: this disposable fixture owns its signal disposition before sleep.
    unsafe {
        let mut action: libc::sigaction = zeroed();
        action.sa_sigaction = libc::SIG_IGN;
        assert_eq!(libc::sigemptyset(&mut action.sa_mask), 0);
        assert_eq!(libc::sigaction(libc::SIGTERM, &action, ptr::null_mut()), 0);
    }
    if let Some(ready_path) = std::env::var_os(READY_SOCK_ENV) {
        let sent = UnixDatagram::unbound()
            .unwrap()
            .send_to(&[READY], ready_path)
            .unwrap();
        assert_eq!(sent, 1);
    }
    thread::sleep(Duration::from_secs(8));
}

#[test]
#[ignore = "exec-only fixture"]
fn fixture_sleep() {
    thread::sleep(Duration::from_secs(8));
}

#[test]
#[ignore = "exec-only fixture"]
fn fixture_mask() {
    assert!(control_signals_blocked(false));
}

#[allow(unsafe_code)]
fn control_signals_blocked(expected: bool) -> bool {
    // SAFETY: read the current thread's mask into initialized storage.
    unsafe {
        let mut mask: libc::sigset_t = zeroed();
        assert_eq!(
            libc::pthread_sigmask(libc::SIG_BLOCK, ptr::null(), &mut mask),
            0
        );
        [libc::SIGTERM, libc::SIGINT, libc::SIGHUP]
            .into_iter()
            .all(|signal| libc::sigismember(&mask, signal) == libc::c_int::from(expected))
    }
}

#[test]
#[ignore = "exec-only fixture"]
#[allow(unsafe_code)]
fn fixture_autoreap() {
    // SAFETY: process-wide action is changed only in this disposable fixture.
    unsafe {
        let mut action: libc::sigaction = zeroed();
        action.sa_sigaction = libc::SIG_IGN;
        assert_eq!(libc::sigemptyset(&mut action.sa_mask), 0);
        assert_eq!(libc::sigaction(libc::SIGCHLD, &action, ptr::null_mut()), 0);
    }
    let Err(error) = ManagedProcess::spawn(
        &std::env::current_exe().unwrap(),
        &fixture_args("fixture_exit"),
    ) else {
        panic!("spawn accepted automatic reaping");
    };
    assert_eq!(error.kind(), io::ErrorKind::Unsupported);
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "exec-only fixture"]
#[allow(unsafe_code)]
fn fixture_fork_member() {
    // SAFETY: these queries target self. The fork child only uses async-signal-
    // safe calls and exits by signal or its own 6-second safety alarm.
    let member = unsafe {
        let own = libc::getpid();
        assert_eq!(libc::getsid(0), own);
        assert_eq!(libc::getpgrp(), own);
        let member = libc::fork();
        if member == 0 {
            libc::alarm(6);
            loop {
                libc::pause();
            }
        }
        member
    };
    assert!(member > 0);
    fs::write("member.pid", member.to_string()).unwrap();
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "exec-only fixture"]
#[allow(unsafe_code)]
fn fixture_subreaper() {
    // SAFETY: only this disposable test supervisor becomes a subreaper. This
    // makes the orphaned fixture member waitable here, not by the main harness.
    assert_eq!(
        unsafe { libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1, 0, 0, 0) },
        0
    );
    let mut child = spawn_fixture("fixture_fork_member");
    // Leave the orphan zombie in the group. This wait must not claim success
    // until it disappears, even though the direct leader has been reaped.
    let failure = child.wait(after(1_000), after(1_100));
    let member: libc::pid_t = fs::read_to_string("member.pid").unwrap().parse().unwrap();
    assert!(member > 0);
    let mut status = 0;
    // SAFETY: wait only on the fixture's own member; this sends no signal.
    let peek = unsafe { libc::waitpid(member, &mut status, libc::WNOHANG) };
    if peek == 0 {
        // The red mutation never signals the member through wait. The real
        // Drop backstop still kills the disposable group and avoids a leak.
        drop(child);
        assert_eq!(unsafe { libc::waitpid(member, &mut status, 0) }, member);
        panic!("owned group member was not cleaned up after the leader was reaped");
    }
    assert_eq!(peek, member);
    assert_eq!(ExitStatus::from_raw(status).signal(), Some(libc::SIGKILL));
    assert_eq!(failure.unwrap_err().kind(), io::ErrorKind::TimedOut);
    assert!(
        matches!(child.wait(after(0), after(1_000)).unwrap(), Outcome::Exited(s) if s.success())
    );
}
