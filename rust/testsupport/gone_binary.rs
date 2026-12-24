//! Shared by unit tests that need a process whose own binary is gone from its path, as a front's is after a rebuild of
//! the shared target or a release swapped under it (procfs then names it "<path> (deleted)"). Included with
//! `#[cfg(test)] #[path = "../../../testsupport/gone_binary.rs"] mod gone_binary;` at the top level of a
//! `src/FILE.rs` (inside an inline module the path would be read from `src/FILE/NAME/`, which does not exist).

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const CHILD: &str = "FLEETD_TEST_GONE_BINARY_GO";

/// Run `then` in a copy of this test binary whose file is removed before `then` starts. `test` is the calling test's
/// full path (`module_path!()` plus its name); the parent runs that one test again in the copy, waits until it is up,
/// removes the copy's file, lets it go on, and fails with the child's output unless the child's test passed.
pub fn in_a_process_whose_binary_is_gone(test: &str, then: impl FnOnce()) {
    if let Some(go) = std::env::var_os(CHILD).map(PathBuf::from) {
        std::fs::write(go.with_extension("ready"), b"").unwrap();
        let began = Instant::now();
        while !go.exists() {
            assert!(began.elapsed() < Duration::from_secs(120), "the parent never said go");
            std::thread::sleep(Duration::from_millis(10));
        }
        then();
        return;
    }
    let name = test.split_once("::").map_or(test, |(_, rest)| rest);
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let this = std::env::current_exe().unwrap();
    // Beside the test binary, so the link below is one: a fab sandbox binds the target at a path of its own, and
    // link(2) refuses to cross a mount even on one filesystem.
    let dir = this.parent().unwrap().join(format!("gone-binary-{}-{stamp}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let bin = dir.join("copy");
    if std::fs::hard_link(&this, &bin).is_err() {
        // Only cp opens the executable for writing. Reap it before exec so a sibling test's fork
        // cannot inherit a writer and cause ETXTBSY.
        let out = Command::new("cp").args(["--preserve=mode", "--"]).arg(&this).arg(&bin).output().unwrap();
        assert!(out.status.success(), "cp {} to {}: {}", this.display(), bin.display(), String::from_utf8_lossy(&out.stderr));
    }
    let go = dir.join("go");
    let mut child = Command::new(&bin)
        .args(["--exact", name, "--test-threads", "1"])
        .env(CHILD, &go)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let began = Instant::now();
    while !go.with_extension("ready").exists() {
        if child.try_wait().unwrap().is_some() || began.elapsed() > Duration::from_secs(120) {
            let _ = child.kill();
            let out = child.wait_with_output().unwrap();
            panic!("the copy never came up: {}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    std::fs::remove_file(&bin).unwrap();
    std::fs::write(&go, b"").unwrap();
    let out = child.wait_with_output().unwrap();
    let said = format!("{}\n{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    let _ = std::fs::remove_dir_all(&dir);
    assert!(out.status.success() && said.contains("1 passed"), "{name} in a process whose binary is gone: {said}");
}
