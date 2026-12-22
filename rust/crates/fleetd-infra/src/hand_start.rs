//! A server a person starts by hand in a terminal: the terminal gets the few lines they act on, and standard error (every
//! duty's telemetry, and what a child it starts says) goes to a file those lines name. A service, a pipe and a host the
//! release door deploys never come here: their standard error is the operator's log.
use std::fs::{File, OpenOptions};
use std::io::{self, IsTerminal as _, Write as _};
use std::os::fd::{AsFd as _, AsRawFd as _};
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

struct Hand {
    screen: File,
    log: PathBuf,
}

static HAND: OnceLock<Hand> = OnceLock::new();

/// Send standard error to `log` (the run before it kept as `.1`) if it is a terminal, and hold the terminal for [`say`].
/// False, with nothing changed, when it is not one.
pub fn take_terminal(log: &Path) -> io::Result<bool> {
    let stderr = io::stderr();
    if !stderr.is_terminal() || HAND.get().is_some() {
        return Ok(false);
    }
    let screen = File::from(stderr.as_fd().try_clone_to_owned()?);
    fresh(log)?;
    Ok(HAND.set(Hand { screen, log: log.to_path_buf() }).is_ok())
}

/// The file the terminal's lines went to, when this process holds a terminal.
pub fn log() -> Option<&'static Path> {
    HAND.get().map(|hand| hand.log.as_path())
}

/// One line for whoever watches this process: standard error, and the terminal it was taken from.
pub fn say(line: &str) {
    // fail-open-allow: a full disk takes no line, and never stops the server
    let _ = io::stderr().write_all(format!("{line}\n").as_bytes());
    show(line);
}

/// One line for the terminal alone.
pub fn show(line: &str) {
    if let Some(hand) = HAND.get() {
        // fail-open-allow: a terminal that is gone takes no line, and never stops the server
        let _ = (&hand.screen).write_all(format!("{line}\n").as_bytes());
    }
}

/// Past `max` bytes the log is renamed to `.1` (one older generation kept) and a fresh one takes standard error.
pub fn bound_log(max: u64) -> io::Result<()> {
    let Some(hand) = HAND.get() else { return Ok(()) };
    match std::fs::metadata(&hand.log) {
        Ok(meta) if meta.len() <= max => Ok(()),
        _ => fresh(&hand.log),
    }
}

/// Standard error on a new file at `log`.
#[allow(unsafe_code)]
fn fresh(log: &Path) -> io::Result<()> {
    let mut older = log.as_os_str().to_owned();
    older.push(".1");
    match std::fs::rename(log, older) {
        Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
        _ => {}
    }
    let file = OpenOptions::new().append(true).create_new(true).mode(0o600).open(log)?;
    // SAFETY: dup2(2) on two descriptors open here; standard error is this process's own, and no Rust value owns it.
    if unsafe { libc::dup2(file.as_raw_fd(), libc::STDERR_FILENO) } < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}
