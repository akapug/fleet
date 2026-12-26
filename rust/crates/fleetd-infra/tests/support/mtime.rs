//! Set a symlink's own mtime without following it (`lutimes`), for tests that age a live link.
//!
//! The door's live link `<artifact_root>/front` is a symlink to a release directory. `File::set_times`
//! follows the symlink and sets the target's mtime, not the link's. The follow check reads the LINK's
//! mtime (`settled`), so a test that ages the link must set the symlink's own mtime. `lutimes` does
//! that; std has no API for it.

use std::path::Path;

/// Set `path`'s mtime to `epoch` seconds since the Unix epoch. For a symlink, this sets the symlink's
/// own mtime, not the target's (the `lutimes` law). Panics if the call fails.
#[cfg(unix)]
#[allow(unsafe_code)]
pub fn set_link_mtime(path: &Path, epoch: f64) {
    let secs = epoch as i64;
    let nanos = ((epoch - secs as f64) * 1e9) as u32;
    let times = [
        libc::timeval { tv_sec: secs as libc::time_t, tv_usec: 0 },
        libc::timeval { tv_sec: secs as libc::time_t, tv_usec: (nanos / 1000) as libc::suseconds_t },
    ];
    let c_path = std::ffi::CString::new(path.as_os_str().as_encoded_bytes()).unwrap();
    // SAFETY: `c_path` is a valid C string pointing to live storage, and `times` points to live
    // writable storage. `lutimes` reads both and does not retain them.
    let rc = unsafe { libc::lutimes(c_path.as_ptr(), times.as_ptr()) };
    assert_eq!(rc, 0, "lutimes on {}: {}", path.display(), std::io::Error::last_os_error());
}

/// A no-op on non-Unix, so a test that calls this compiles everywhere.
#[cfg(not(unix))]
pub fn set_link_mtime(_path: &Path, _epoch: f64) {}