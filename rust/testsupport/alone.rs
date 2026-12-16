//! A test that changes process-wide state runs alone, in a fresh copy of its test binary.
//!
//! The tests of one suite binary run side by side in one process, so the environment, the working directory and the
//! umask are every sibling's: a test's `std::env::set_var("PATH", ..)` is a sibling's `Command::new("git")` (12-08, a
//! sibling's spawn failed ENOENT, job_6c9d94038f44394f29898047). Such a test's first line is `alone!();`: the test then
//! runs in a child copy of this binary, `--exact` and on one thread, and passes or fails with it. In the child the
//! body runs and changes what it likes, with no sibling to see it; the parent's own state never changes. The test keeps
//! its name (`module::test` in this binary), so a red names the same test the land gate and ledger/verdicts.py read.
//!
//! The children of one module run one at a time, as that module's tests did under the locks they took in a binary of
//! their own; children of different modules run side by side.
//!
//! Every suite binary includes this one file (`#[macro_use] #[path = "../../../testsupport/alone.rs"] mod alone;` as
//! its first module), so there is one copy of the guard, not one per crate.
#![allow(dead_code, unused_macros)]

use std::collections::HashMap;
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};

/// The child's mark: the exact name of the one test it was started to run.
pub const MARK: &str = "FLEETD_TEST_ALONE";

/// Run the test named by `here` (the type name of a fn item declared inside it, `<binary>::<module>::<test>::here`)
/// alone in a child copy of this binary and assert it passed. True when it ran in a child (the caller returns); false
/// inside that child, where the body runs.
pub fn run(here: &str) -> bool {
    let name = test_name(here);
    if std::env::var_os(MARK).is_some_and(|v| v == name.as_str()) {
        return false;
    }
    let module = name.rsplit_once("::").map_or("", |(m, _)| m).to_owned();
    let gate = {
        static MODULES: Mutex<Option<HashMap<String, Arc<Mutex<()>>>>> = Mutex::new(None);
        let mut map = MODULES.lock().unwrap_or_else(PoisonError::into_inner);
        Arc::clone(map.get_or_insert_with(HashMap::new).entry(module).or_default())
    };
    let _one = gate.lock().unwrap_or_else(PoisonError::into_inner);
    let out = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", &name, "--test-threads=1", "--nocapture", "--include-ignored"])
        .env(MARK, &name)
        .stdin(Stdio::null())
        .output()
        .expect("run this test binary again");
    let (stdout, stderr) = (String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    // The child's own libtest lines go into this test's captured output marked as the child's, so no reader of the
    // run's log (ledger/verdicts.py, scripts/land --itemize, test-workspace's census) takes a child's "test ...",
    // "failures:" or "test result:" line for one of this binary's; its panic is this test's reason.
    for line in stderr.lines().chain(stdout.lines()) {
        println!("alone child| {line}");
    }
    let why = stderr.lines().skip_while(|l| !l.contains("panicked at")).nth(1).unwrap_or("no panic line").trim();
    assert!(out.status.success(), "{why} (run alone in a child copy of this binary: {})", out.status);
    assert!(stdout.contains("test result: ok. 1 passed"), "run alone, the child copy of this binary selected no test");
    true
}

/// `<binary>::<module>::<test>::here` -> `<module>::<test>`, the name libtest gives the test in this binary.
fn test_name(here: &str) -> String {
    let path = here.strip_suffix("::here").expect("alone!() names its test through a fn item called here");
    let (_, name) = path.split_once("::").expect("a test inside a module of its binary");
    name.to_owned()
}

/// The first line of a test that changes process-wide state: run it alone (see the module doc).
macro_rules! alone {
    () => {{
        fn here() {}
        if $crate::alone::run(::std::any::type_name_of_val(&here)) {
            return;
        }
    }};
}

// The guard's own tooth lives in rust/crates/fleetd-infra/tests/alone_tooth.rs rather than here: defining a #[test]
// inside this shared file duplicates the exact same itemized identity (`suite:tests/suite.rs::alone::...` and
// `suite_c:tests/suite_c.rs::alone::...`) across every crate's suite binary, leaving scripts/land unable to resolve a
// unique owner target for LOAD reruns or attribution (checks/testowners.go).
