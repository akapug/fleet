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
