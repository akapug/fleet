//! Observe a regular fixture file's opens without a FIFO, thread, or time-based assertion.

use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

/// Arm an inode watch and return a nonblocking observation of the next open event.
/// Serial readers can drain one event per open/close pair (concurrent opens may coalesce). inotify merges an event into an
/// identical one still unread, so two opens count as one when no IN_CLOSE_NOWRITE came between them: a descriptor still
/// referenced past its close does that, and a process spawned by any other thread of the test binary holds a copy of every
/// descriptor until it execs. Count in a binary of its own, or drain after each open.
pub fn probe(path: &Path) -> io::Result<impl Fn() -> io::Result<bool>> {
    let path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
    // SAFETY: valid flags. The returned descriptor has no other owner.
    #[allow(unsafe_code)]
    let file = unsafe {
        let fd = libc::inotify_init1(libc::IN_NONBLOCK | libc::IN_CLOEXEC);
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        File::from_raw_fd(fd)
    };
    // Close events keep inotify from merging consecutive identical opens before the reader drains them.
    let mask = libc::IN_OPEN | libc::IN_CLOSE_NOWRITE;
    // SAFETY: `file` owns the descriptor and `path` is NUL-terminated.
    #[allow(unsafe_code)]
    let wd = unsafe { libc::inotify_add_watch(file.as_raw_fd(), path.as_ptr(), mask) };
    if wd < 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(move || loop {
        // A file watch has no trailing entry name. One read fits one event header.
        let mut event = [0u8; std::mem::size_of::<libc::inotify_event>()];
        match (&file).read(&mut event) {
            Ok(n) if n == event.len() && i32::from_ne_bytes(event[..4].try_into().unwrap()) == wd => {
                match u32::from_ne_bytes(event[4..8].try_into().unwrap()) {
                    libc::IN_OPEN => return Ok(true),
                    libc::IN_CLOSE_NOWRITE => continue,
                    _ => (),
                }
            }
            Ok(_) => (),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(e),
        }
        return Err(io::Error::other("unexpected file-open watch event"));
    })
}

/// The merge, with the reference a concurrent spawn would hold made by hand: undrained, two opens read as one; drained
/// after each, both are seen.
#[test]
fn a_reference_held_past_its_close_merges_the_next_open_unless_drained() {
    let path = std::env::temp_dir().join(format!(
        "fleetd-open-probe-held-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now(),
    ));
    File::create_new(&path).unwrap();
    let seen = probe(&path).unwrap();
    let count = || std::iter::from_fn(|| seen().unwrap().then_some(())).count();
    let first = File::open(&path).unwrap();
    let held = first.try_clone().unwrap();
    drop(first);
    drop(File::open(&path).unwrap());
    assert_eq!(count(), 1, "two opens with a reference held between them merge into one event");
    drop(held);
    let _ = count();
    let first = File::open(&path).unwrap();
    let held = first.try_clone().unwrap();
    drop(first);
    let drained = count();
    drop(File::open(&path).unwrap());
    assert_eq!(drained + count(), 2, "drained after each open, both are counted");
    drop(held);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn observes_only_an_open_and_never_waits_for_one() {
    let path = std::env::temp_dir().join(format!(
        "fleetd-open-probe-{}-{:?}",
        std::process::id(),
        std::time::SystemTime::now(),
    ));
    File::create_new(&path).unwrap();
    let seen = probe(&path).unwrap();
    assert!(!seen().unwrap());
    File::open(&path).unwrap();
    assert!(seen().unwrap());
    assert!(!seen().unwrap());
    std::fs::remove_file(path).unwrap();
}
