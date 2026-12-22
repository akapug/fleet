//! One test's own root: a home, the state under it and its pinned settings words, passed to the code under test
//! explicitly, never through the environment.
//!
//! Nothing here sets an environment variable, the working directory or the umask (checks test-globals refuses those
//! in tests, alone!() or not): a child that needs the home gets it with `Command::env("HOME", home.path())`.
//!
//! A suite binary includes this one file (`#[path = "../../../testsupport/home.rs"] mod home;`), as with alone.rs, so
//! there is one copy of the fixture, not one per test file.
#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

/// A test's own root (see the module doc). The home is `path()`; everything the test writes goes under it.
pub struct Home {
    own: PathBuf,
    home: PathBuf,
}

impl Home {
    /// A fresh, empty home for the test that names itself by `tag`, its parent a dir no other test draws from.
    pub fn new(tag: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let seq = SEQ.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_nanos());
        let own = std::env::temp_dir().join(format!("fleet-test-{tag}-{}-{seq}-{nanos}", std::process::id()));
        let home = own.join("home");
        fs::create_dir_all(&home).unwrap_or_else(|e| panic!("create test home {}: {e}", home.display()));
        Self { own, home }
    }

    /// The home: pass it to the code under test (a settings root, a global dir, a child's HOME).
    pub fn path(&self) -> &Path {
        &self.home
    }

    /// `rel` under the home.
    pub fn join(&self, rel: impl AsRef<Path>) -> PathBuf {
        self.home.join(rel)
    }

    /// Write `body` at `rel` under the home, its dirs made, and return the path.
    pub fn write(&self, rel: impl AsRef<Path>, body: impl AsRef<[u8]>) -> PathBuf {
        let path = self.join(rel);
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir).unwrap_or_else(|e| panic!("create {}: {e}", dir.display()));
        }
        fs::write(&path, body).unwrap_or_else(|e| panic!("write {}: {e}", path.display()));
        path
    }

    /// Pin settings words by name: `json` is the home's settings.json (an object of setting key to value).
    pub fn settings(&self, json: &str) -> PathBuf {
        self.write("settings.json", json)
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.own);
    }
}
