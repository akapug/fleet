//! A test's private folder: made once, gone when the test ends — green or red.
//!
//! The value derefs to `Path`, so `scratch.join(..)`, `&scratch` and `scratch.to_string_lossy()` read as the path
//! they always were; the binding must outlive the folder's last use, which a local declared before its users does.
//!
//! A suite binary includes this file once and reaches it as `crate::scratch::Scratch` (clippy's duplicate_mod).
#![allow(dead_code)]

use std::fs;
use std::ops::Deref;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(1);

/// A private test folder, removed on drop. See the module head.
pub struct Scratch(PathBuf);

impl Scratch {
    /// A fresh folder under the system temp dir, named `g5t-<tag>-<pid>-<n>`.
    pub fn new(tag: &str) -> Scratch {
        Scratch::under(std::env::temp_dir(), tag)
    }

    /// As `new`, under `base` — the short tmp a socket-holding folder needs, resolved by the caller as it was.
    pub fn under(base: impl AsRef<Path>, tag: &str) -> Scratch {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = base
            .as_ref()
            .join(format!("g5t-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        if let Some(parent) = dir.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).expect("scratch base");
        }
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => panic!("scratch dir: {e}"),
        }
        Scratch(fs::canonicalize(&dir).expect("scratch dir resolves"))
    }

    /// The folder's path.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Deref for Scratch {
    type Target = Path;

    fn deref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<Path> for Scratch {
    fn as_ref(&self) -> &Path {
        &self.0
    }
}

impl AsRef<std::ffi::OsStr> for Scratch {
    fn as_ref(&self) -> &std::ffi::OsStr {
        self.0.as_os_str()
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
