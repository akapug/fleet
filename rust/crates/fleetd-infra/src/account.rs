//! Account home and login lookup through libc's reentrant passwd API (with the system's NSS / Open Directory configuration).

use std::ffi::{CStr, CString, OsString};
use std::io;
use std::mem::MaybeUninit;
use std::os::unix::ffi::OsStringExt;
use std::path::PathBuf;
use std::ptr;

pub enum Account<'a> {
    Uid(u32),
    Name(&'a str),
}

/// Resolved passwd record for one local OS account (`getpwnam_r` / `getpwuid_r`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswdEntry {
    pub name: String,
    pub uid: u32,
    pub gid: u32,
    pub home: PathBuf,
}

/// Look up one `passwd` entry via `getpwnam_r` / `getpwuid_r` and extract a field from the live entry while
/// its backing buffer is valid.
#[allow(unsafe_code)]
fn lookup_passwd<T>(
    account: Account<'_>,
    extract: impl FnOnce(&libc::passwd) -> io::Result<T>,
) -> io::Result<Option<T>> {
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
        // SAFETY: a successful, non-null result points to the initialized entry backed by `buf`.
        let passwd = unsafe { &*result };
        return extract(passwd).map(Some);
    }
}

/// The account's home, or `None` when no such account exists. An NSS error is not a missing account.
#[allow(unsafe_code)]
pub fn home(account: Account<'_>) -> io::Result<Option<OsString>> {
    lookup_passwd(account, |passwd| {
        let dir = passwd.pw_dir;
        if dir.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "passwd has no home field",
            ));
        }
        // SAFETY: pw_dir is a NUL-terminated string in buf, copied while the buffer is still live.
        let bytes = unsafe { CStr::from_ptr(dir) }.to_bytes();
        Ok(OsString::from_vec(bytes.to_vec()))
    })
}

/// The account's login name (`pw_name`) for `uid`, or `None` when no such account exists.
/// Uses `getpwuid_r` so macOS Open Directory and Linux NSS accounts both resolve without `/etc/passwd` parsing.
#[allow(unsafe_code)]
pub fn login(uid: u32) -> io::Result<Option<String>> {
    lookup_passwd(Account::Uid(uid), |passwd| {
        let name = passwd.pw_name;
        if name.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "passwd has no name field",
            ));
        }
        // SAFETY: pw_name is a NUL-terminated string in buf, copied while the buffer is still live.
        let bytes = unsafe { CStr::from_ptr(name) }.to_bytes();
        let text = std::str::from_utf8(bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "passwd name is not UTF-8"))?;
        Ok(text.to_owned())
    })
}

/// Look up the full passwd record (`name`, `uid`, `gid`, `home`) for `account`, or `None` when absent.
#[allow(unsafe_code)]
pub fn lookup(account: Account<'_>) -> io::Result<Option<PasswdEntry>> {
    lookup_passwd(account, |passwd| {
        if passwd.pw_name.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "passwd has no name field",
            ));
        }
        if passwd.pw_dir.is_null() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "passwd has no home field",
            ));
        }
        // SAFETY: pw_name and pw_dir are NUL-terminated strings in buf, copied while buf is live.
        let name_bytes = unsafe { CStr::from_ptr(passwd.pw_name) }.to_bytes();
        let name = std::str::from_utf8(name_bytes)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "passwd name is not UTF-8"))?
            .to_owned();
        let home_bytes = unsafe { CStr::from_ptr(passwd.pw_dir) }.to_bytes();
        let home = PathBuf::from(OsString::from_vec(home_bytes.to_vec()));
        Ok(PasswdEntry {
            name,
            uid: passwd.pw_uid,
            gid: passwd.pw_gid,
            home,
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_resolves_current_uid() {
        let uid = crate::fs::current_uid();
        let got = login(uid).expect("getpwuid_r for current uid must not fail");
        let name = got.expect("current uid must have a passwd login");
        assert!(!name.is_empty(), "login name must be non-empty");
        let entry = lookup(Account::Name(&name))
            .expect("getpwnam_r for current login must not fail")
            .expect("current login must exist");
        assert_eq!(entry.uid, uid);
        assert_eq!(entry.name, name);
        assert!(entry.home.is_absolute());
    }
}
