//! Account home lookup through libc's reentrant passwd API (with the system's NSS configuration).

use std::ffi::{CStr, CString, OsString};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStringExt;
use std::ptr;

pub enum Account<'a> {
    Uid(u32),
    Name(&'a str),
}

/// The account's home, or `None` when no such account exists. An NSS error is not a missing account.
#[allow(unsafe_code)]
pub fn home(account: Account<'_>) -> io::Result<Option<OsString>> {
    let name = match account {
        Account::Name(name) => Some(CString::new(name)?),
        Account::Uid(_) => None,
    };
    let mut buf = vec![0; 1024];
    loop {
        let mut entry = MaybeUninit::<libc::passwd>::uninit();
        let mut result = ptr::null_mut();
        // SAFETY: libc borrows the name and writes into a passwd slot, a result pointer, and the
        // supplied byte buffer, all live for the call. The name, when present, is NUL-terminated.
        let rc = unsafe {
            match &name {
                Some(name) => libc::getpwnam_r(
                    name.as_ptr(),
                    entry.as_mut_ptr(),
                    buf.as_mut_ptr(),
                    buf.len(),
                    &mut result,
                ),
                None => {
                    let Account::Uid(uid) = account else {
                        unreachable!()
                    };
                    libc::getpwuid_r(
                        uid,
                        entry.as_mut_ptr(),
                        buf.as_mut_ptr(),
                        buf.len(),
                        &mut result,
                    )
                }
            }
        };
        if rc == libc::ERANGE && buf.len() < 1024 * 1024 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        if rc != 0 {
            return Err(io::Error::from_raw_os_error(rc));
        }
        if result.is_null() {
            return Ok(None);
        }
        // SAFETY: a successful, non-null result points to the initialized entry.
        let dir = unsafe { (*result).pw_dir };
        if dir.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "passwd has no home field",
            ));
        }
        // SAFETY: pw_dir is a NUL-terminated string in buf, copied while the buffer is still live.
        let bytes = unsafe { CStr::from_ptr(dir) }.to_bytes();
        return Ok(Some(OsString::from_vec(bytes.to_vec())));
    }
}
