//! Signal disposition helpers for waitable child processes.

use std::io;
use std::mem::zeroed;
use std::ptr;

/// Check the current SIGCHLD disposition without changing it. Call before
/// spawning a child that must remain waitable. This cannot detect a competing
/// waiter or a subsequent change to the disposition.
#[allow(unsafe_code)]
pub fn require_waitable_children() -> io::Result<()> {
    // SAFETY: a null input queries SIGCHLD without altering process state; old
    // is writable storage for the kernel response.
    let mut old: libc::sigaction = unsafe { zeroed() };
    if unsafe { libc::sigaction(libc::SIGCHLD, ptr::null(), &mut old) } != 0 {
        return Err(io::Error::last_os_error());
    }
    if old.sa_sigaction == libc::SIG_IGN || old.sa_flags & libc::SA_NOCLDWAIT != 0 {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "SIGCHLD automatically reaps managed children",
        ));
    }
    Ok(())
}

/// In a child between fork and exec: SIGTERM, SIGINT and SIGHUP act on it as on any program. The server blocks them on
/// its threads ([`crate::signals::ControlSignals`]), and a mask survives exec.
#[allow(unsafe_code)]
pub(crate) fn restore_control_signals() -> io::Result<()> {
    // SAFETY: valid signals and initialized, writable signal structures. Only
    // the post-fork child runs this; unrelated inherited mask bits stay set.
    unsafe {
        let mut action: libc::sigaction = zeroed();
        let mut mask: libc::sigset_t = zeroed();
        action.sa_sigaction = libc::SIG_DFL;
        if libc::sigemptyset(&mut action.sa_mask) != 0 || libc::sigemptyset(&mut mask) != 0 {
            return Err(io::Error::last_os_error());
        }
        for sig in [libc::SIGTERM, libc::SIGINT, libc::SIGHUP] {
            if libc::sigaction(sig, &action, ptr::null_mut()) != 0
                || libc::sigaddset(&mut mask, sig) != 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        if libc::sigprocmask(libc::SIG_UNBLOCK, &mask, ptr::null_mut()) != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    #[test]
    fn default_sigchld_is_waitable() {
        require_waitable_children().expect("default SIGCHLD must remain waitable");
    }

    #[test]
    fn refuses_automatic_sigchld_reaping() {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--ignored",
                "--exact",
                "managed_process::tests::fixture_autoreap",
            ])
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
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
        let err = require_waitable_children().expect_err("SIG_IGN must be refused");
        assert_eq!(err.kind(), io::ErrorKind::Unsupported);
    }
}
