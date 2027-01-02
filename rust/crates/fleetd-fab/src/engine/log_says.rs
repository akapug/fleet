//! What the end of a job's log says that its exit does not. A script ending in `; echo rc=$?` or `| tail` exits 0 over a
//! failed test, so the job reads green. The answer quotes the log and judges nothing: a step may be meant to fail.
//! And a job that failed because it had no docker reads as its own red.

use fleetd_infra::regex::Regex;
use std::collections::BTreeMap;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::LazyLock;

use super::{disk_full_line, full_disk_end, ExecutionOutput};
use crate::job_kinds::StepUse;

/// How much of an ended attempt's log fabd reads for what it says.
pub(super) const LOG_END_BYTES: usize = 65_536;

pub(super) const WIDE_END_BYTES: usize = 1 << 20;
pub(crate) const RED_TESTS_KEY: &str = "red_tests";
/// On a finished job whose log ends in `land-tests`' count of red rows: `tests: 1 of 9796 red: NAME`.
pub(crate) const TESTS_RED_KEY: &str = "tests_red";

pub(crate) fn tests_red(tail: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(tail);
    let (count, names) = text.lines().rev().find_map(|l| l.strip_prefix("land-tests: ")?.split_once(" failed: "))?;
    count.split_once(" of ").filter(|(a, b)| a.parse::<u64>().is_ok() && b.parse::<u64>().is_ok())?;
    Some(format!("tests: {count} red: {}", names.trim_end()))
}

/// On a finished failed Clippy job: warning spans when no `error[E....]` occurred (empty array when
/// compiler errors were present or no warning spans existed; absent for non-JSON-compiler logs).
pub(crate) const CLIPPY_WARNINGS_KEY: &str = "clippy_warnings";
/// Maximum red test entries stored per job so compact job docs remain bounded.
pub(crate) const MAX_RED_TESTS: usize = 64;
/// Maximum Clippy warning entries stored per job so compact job docs remain bounded.
const MAX_CLIPPY_WARNINGS: usize = 32;

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ClippyWarning {
    pub(crate) file: String,
    pub(crate) line: u64,
    pub(crate) code: String,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(tag = "runner", rename_all = "lowercase")]
pub(crate) enum RedTest {
    Cargo {
        #[serde(rename = "crate", skip_serializing_if = "Option::is_none")]
        crate_name: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        target: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        suite: Option<String>,
        test: String,
    },
    Go {
        #[serde(skip_serializing_if = "String::is_empty", default)]
        package: String,
        test: String,
    },
    /// unittest's `module.Class` or pytest's file, and the test in it.
    Python { suite: String, test: String },
}

pub(crate) fn read_log_tail(path: &str, max_bytes: usize) -> Vec<u8> {
    // fail-open-allow: reading own attempt log tail to inspect for ENOSPC/SIGBUS or a red under exit 0
    let Ok(mut f) = File::open(path) else { return Vec::new() };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    if len > max_bytes as u64 { let _ = f.seek(SeekFrom::Start(len - max_bytes as u64)); }
    let mut buf = Vec::new();
    let _ = f.take(max_bytes as u64).read_to_end(&mut buf);
    buf
}

#[derive(Default)]
pub(super) struct EndLog {
    /// The last WIDE_END_BYTES of the log, read for every run that ended, also a cancelled or overrun one.
    pub(super) wide: Vec<u8>,
    pub(super) lacks_tool: bool,
    pub(super) lacks_tool_move: bool,
    pub(super) not_executable: Option<String>,
    pub(super) cut_at_wall: bool,
    pub(super) box_refused: bool,
    /// Of a run of a part: the job that answered the rest (crate::reds_first).
    pub(super) again_of: Option<String>,
    pub(super) red_tests: Vec<RedTest>,
    pub(super) tests_red: Option<String>,
    pub(super) clippy_warnings: Option<Vec<ClippyWarning>>,
    pub(super) disk_full_hit: Option<String>,
    pub(super) full_disk_end: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) failed: bool,
    pub(super) zero_tests_fail: bool,
    pub(super) test_summary: Option<TestSummary>,
    pub(super) tests_ran: Option<usize>,
    pub(super) wall_word: Option<String>,
}

impl EndLog {
    /// `filters`: the names each `cargo test` of the job's command filters by.
    /// `node_test_cmd`: whether the job's command runs `node --test` alone, wraps a runner, or runs another/compound command.
    pub(super) fn inspect<E>(run_result: &Result<ExecutionOutput, E>, filters: &[Vec<String>], node_test_cmd: NodeTestCommand) -> Self {
        let Ok(o) = run_result else { return Self::default() };
        let wide = read_log_tail(&o.log_path, WIDE_END_BYTES);
        if o.cancelled || o.overrun {
            let wall_word = o.overrun.then(|| wall_cut_word(&wide)).flatten();
            return Self { wide, wall_word, ..Self::default() };
        }
        let wide_cut = wide.len() == WIDE_END_BYTES;
        let buf = &wide[wide.len().saturating_sub(LOG_END_BYTES)..];
        let again_of = crate::reds_first::again_of(buf);
        let test_summary = test_summary(&wide, wide_cut);
        let tests_ran = test_summary.as_ref().map(|s| s.ran);
        let (lacks_tool, lacks_tool_move, not_executable, cut_at_wall, disk_full_hit, full_disk_end, reason, failed, zero_tests_fail) = if o.exit_code != 0 {
            let move_ok = matches!(o.exit_code, 126 | 127) && missing_tool_in_log(buf);
            let not_exec = if matches!(o.exit_code, 126 | 127) { not_executable_in_tree(buf) } else { None };
            // `timeout`'s own 124, with no word of whose timeout it was: the job's command ran past a bound it named.
            let cut = o.exit_code == 124 && !cut_named_in_log(buf);
            let says = no_docker(buf).or_else(|| no_namespace(buf)).or_else(|| no_kvm(buf)).or_else(|| no_card(buf)).or_else(|| no_target(buf))
                .or_else(|| first_compiler_error(buf))
                .or_else(|| not_exec.as_deref().map(not_executable_why));
            (no_tool(o.exit_code, buf), move_ok && not_exec.is_none(), not_exec, cut, disk_full_line(buf), full_disk_end(buf), says, false, false)
        } else {
            let ran_tests = test_summary.as_ref().is_some_and(|s| s.ran > 0);
            let said = log_says_with_cmd(&wide, wide_cut, node_test_cmd);
            let kept = if again_of.is_some() && !ran_tests {
                said
            } else {
                with_empty_filter(said, &wide, wide_cut, filters).filter(|ls| ls.failed || again_of.is_none())
            };
            match kept {
                Some(ls) => (false, false, None, false, None, None, Some(ls.reason), ls.failed, ls.zero_tests_fail),
                None => (false, false, None, false, None, None, None, false, false),
            }
        };
        let box_refused = o.exit_code == 97 && box_refused(buf);
        let (red_tests, clippy_warnings) = if o.exit_code != 0 || failed {
            (extract_red_tests(&wide, wide_cut), extract_clippy_warnings(&wide, wide_cut))
        } else {
            (Vec::new(), None)
        };
        let tests_red = tests_red(&wide);
        Self { tests_red, wide, lacks_tool, lacks_tool_move, not_executable, cut_at_wall, box_refused, again_of, red_tests, clippy_warnings, disk_full_hit, full_disk_end, reason, failed, zero_tests_fail, test_summary, tests_ran, wall_word: None }
    }
}

/// This is no verdict. The wall cut the run, so `test_summary` stays None beside it (inspect above); what it says is how
/// much of the work was done before the wall, not what the tests came to.
pub(super) fn wall_cut_word(wide: &[u8]) -> Option<String> {
    static COLOUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    // One line a runner closed with an outcome: libtest's `test <name> ... ok`, and `go test -v`'s `--- PASS: TestX`.
    // A test still running at the wall has no such line and is not counted.
    static OUTCOME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^test \S+ \.\.\. (?:ok|FAILED|ignored)\b|^--- (?:PASS|FAIL): ").unwrap());
    let lossy = String::from_utf8_lossy(wide);
    let text = COLOUR.replace_all(&lossy, "");
    let ran = text.lines().filter(|l| OUTCOME.is_match(l.trim_end())).count();
    // Part of the log was not read: the count is a floor, as `test_summary` says of a cut log.
    let floor = if wide.len() == WIDE_END_BYTES { "at least " } else { "" };
    (ran > 0).then(|| format!("{floor}{} had finished before", plural(ran, "test", "tests")))
}

/// Whether the log names whose timeout cut the run (a `timeout:` line, or a runner's own wall word), so 124 is the job's
/// own verdict and not a box that was slow under it.
fn cut_named_in_log(tail: &[u8]) -> bool {
    static CUT: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)timeout: (?:sending|the command)|wall exceeded|exceeded its \d+ ?s wall|timed out after").unwrap()
    });
    CUT.is_match(&String::from_utf8_lossy(tail))
}

/// `job.get` carries it as the job's reason and `job.wait` prints it on one line.
const MAX_CHARS: usize = 200;
const RED_ON_PURPOSE_PREFIX: &str = "red on purpose: ";
/// Appended to a log-failed refusal reason so a seat running an intentional dual proof sees the opt-out.
const RED_ON_PURPOSE_HINT: &str = "; intentional red? print \"red on purpose: NAME\" at end";
/// Appended to a TEST-kind count-0 failure reason so an intentional empty filter sees the opt-out.
pub(super) const ZERO_TESTS_HINT: &str = "; meant 0 tests? print \"red on purpose: NAME\" at end";

/// A shell or OS diagnostic that a required command/tool could not be found or executed. Read by [missing_tool_in_log]
/// and, at a line, by [not_executable_in_tree]: the last of these is the word that decided the run.
static MISSING: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)command not found|:\s+not found\b|(?:is|may) not (?:be )?installed|no such (?:command|subcommand|file or directory)|permission denied|exec format error").unwrap()
});

/// Whether `tail` carries a shell or OS diagnostic that a required command/tool could not be found or executed.
/// Used with exit 126/127 to distinguish a box lacking a tool from a script explicitly exiting 127 with its own error.
pub(super) fn missing_tool_in_log(tail: &[u8]) -> bool {
    MISSING.is_match(&String::from_utf8_lossy(tail))
}

pub(super) fn not_executable_in_tree(tail: &[u8]) -> Option<String> {
    // The shell's last word decided the run: an earlier denial says nothing when a later line says a tool is missing
    // (the job still lacks it, so it still moves). A fixed pattern is a hand-written scanner in this crate, so the
    // path is the field before the denial: split on `: `, take the one before last.
    let mut decided: Option<String> = None;
    for line in String::from_utf8_lossy(tail).lines() {
        let lower = line.to_ascii_lowercase();
        // A denial is the end only while nothing after it says otherwise: a later missing tool, or a later denial whose
        // path is no file of the tree, clears it, and the job moves as today.
        if MISSING.is_match(&lower) && !lower.ends_with("permission denied") { decided = None; continue; }
        if !lower.ends_with("permission denied") { continue; }
        let fields: Vec<&str> = line.trim_end().split(": ").collect();
        if fields.len() < 3 { continue; }
        let path = fields[fields.len() - 2].trim();
        if path.is_empty() || path.contains(char::is_whitespace) { continue; }
        if path.starts_with("./") || path.starts_with(".\\") || (!path.starts_with('/') && path.contains('/')) { decided = Some(path.to_owned()); }
        else { decided = None; }
    }
    decided
}

pub(super) fn not_executable_why(path: &str) -> String {
    format!("{path} is not executable: chmod +x and commit it, or run it with bash {path}")
}

/// Whether the node said it refused the job before its command ran. Its exit 97 alone does not say so: a command that ended
/// 0 and left a promised artifact unwritten ends 97 too (`artifact.error_exit`), and that is the job's own red.
fn box_refused(tail: &[u8]) -> bool {
    static REFUSED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^fabd-node: (?:refused before work: |the job was not started: |profile (?:keep|home|view) \w+ refused$)").unwrap()
    });
    String::from_utf8_lossy(tail).lines().any(|l| REFUSED.is_match(l))
}

/// Whether `text` holds the closing count of a runner `test_summary` does not read (unittest, pytest, node --test, cargo
/// bench) that ran something: cargo's 0 beside it is not the job's.
fn other_tests_ran(text: &str) -> bool {
    static RAN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^Ran [1-9]\d* tests? in \d|^(?:=+ )?[1-9]\d* passed\b.* in \d|^(?:ℹ|#) pass [1-9]|^test result: .* [1-9]\d* measured;").unwrap()
    });
    text.lines().any(|l| RAN.is_match(l))
}

/// Whether a failed job ended as on a box that lacks a tool: the shell's own exits for a command it cannot find or run, or a
/// line that says so of a program, a toolchain or a target.
pub(super) fn no_tool(exit: i32, tail: &[u8]) -> bool {
    static LOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)command not found|(?:is|may) not (?:be )?installed|no such (?:command|subcommand)").unwrap());
    matches!(exit, 126 | 127) || LOST.is_match(&String::from_utf8_lossy(tail))
}

/// The words of [no_docker].
pub(super) const ASK_DOCKER: &str = "its log says docker could not be reached: a job has the node's docker only when it asks. To ask, add --docker to the fab command (it needs the right job.docker)";

/// What to do, when `tail` holds a line of a docker client that found no docker. For a failed job that ran without the
/// node's socket (`fab.docker_requires_ask`): one that had it failed on something else.
pub(super) fn no_docker(tail: &[u8]) -> Option<String> {
    static LOST: LazyLock<Regex> = LazyLock::new(|| {
        // A docker client's own words: a job that only lists or names docker.sock has not tried to reach a server.
        Regex::new(r"(?i)cannot connect to the docker daemon|failed to connect to the docker api|permission denied.*docker\.sock|\bdocker: (?:command )?not found").unwrap()
    });
    LOST.is_match(&String::from_utf8_lossy(tail)).then(|| ASK_DOCKER.to_owned())
}

/// What to do, when `tail` holds a line of a browser, bwrap or unshare that may not make a namespace inside the job's sandbox.
fn no_namespace(tail: &[u8]) -> Option<String> {
    static LOST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"No usable sandbox!|/proc/self/uid_map: Operation not permitted|unshare failed: Operation not permitted|No permissions to create (?:a )?new namespace").unwrap()
    });
    LOST.is_match(&String::from_utf8_lossy(tail))
        .then(|| format!("its log says a program could not make a sandbox of its own: a job runs in one already. To give it a small machine of its own, add --require {}", crate::requirements::OWN_KERNEL_ASK))
}

/// What to do, when `tail` holds a line of a virtual machine that could not open /dev/kvm (SANDBOX_SH closes it to a job that did not ask).
fn no_kvm(tail: &[u8]) -> Option<String> {
    static LOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)(?:/dev/kvm|kvm kernel module)\b.*(?:permission denied|not writable)|permission denied\b.*/dev/kvm").unwrap());
    LOST.is_match(&String::from_utf8_lossy(tail))
        .then(|| "its log says /dev/kvm could not be opened: a job has it only when it asks. To ask, add --require probe=kvm-qemu to the fab command".to_owned())
}

/// What to do, when `tail` holds a program's word that it found no graphics card (SANDBOX_SH closes them to a job that did not ask).
fn no_card(tail: &[u8]) -> Option<String> {
    static LOST: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)/dev/(?:nvidia|kfd|dri/render)\S*.*(?:permission denied|no such file)|(?:permission denied|no such file)\b.*/dev/(?:nvidia|kfd|dri/render)|nvidia-smi has failed|failed to initialize nvml|no cuda gpus are available|no cuda-capable device").unwrap());
    LOST.is_match(&String::from_utf8_lossy(tail))
        .then(|| "its log says a program found no graphics card: a job sees one only when it asks. To ask, add --work-kind card to the fab command, and --host with a computer that has one".to_owned())
}

/// What to do, when `tail` holds rustup's or rustc's word that this box lacks a compile target: a job cannot add
/// one, the toolchain is read-only to it.
fn no_target(tail: &[u8]) -> Option<String> {
    static LOST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"toolchains/([^/\s]+?)-(?:x86_64|aarch64)-[^/\s]+/lib/rustlib/([a-z0-9_]+-[^/\s']+)\S*: Read-only file system|the `([a-z0-9_]+-[^`]+)` target may not be installed").unwrap()
    });
    let text = String::from_utf8_lossy(tail);
    let c = LOST.captures(&text)?;
    let ask = match (c.get(1), c.get(2), c.get(3)) {
        (Some(version), Some(target), _) => format!("rust_toolchain_target={}+{}", version.as_str(), target.as_str()),
        (_, _, target) => format!("rust_target={}", target?.as_str()),
    };
    Some(format!("its log says this box has no such compile target, and a job cannot add one. To be placed where it is, add --require {ask} to the fab command, once for each target it builds"))
}

static RUSTC_ERR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^error(?:\[E\d+\])?: .+").unwrap());
/// rustc's line naming where the error stands: `    --> crates/mesh-node/src/x.rs:1432:28`.
static RUSTC_WHERE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*--> ([^\s]+)$").unwrap());

/// The first thing that decided a failed run, read off `tail`, or None when its last LOG_END_BYTES hold no rustc error.
/// The words of a log are data: one line, cut at MAX_CHARS.
pub(super) fn first_compiler_error(tail: &[u8]) -> Option<String> {
    static COLOUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    let lossy = String::from_utf8_lossy(tail);
    let text = COLOUR.replace_all(&lossy, "");
    let mut where_at: Option<String> = None;
    let mut said: Option<String> = None;
    for line in text.lines().map(str::trim_end) {
        if let Some(capture) = RUSTC_WHERE.captures(line) {
            // A span stands beside the error it belongs to, and beside no other.
            if said.is_some() && where_at.is_none() {
                where_at = Some(capture[1].to_owned());
            }
        } else if let Some(err) = RUSTC_ERR.captures(line) {
            // The first error is the one that decided the run; the ones after it say the same thing again. Cargo's own
            // `test failed, to rerun pass` closes a run whose tests ran, so it names no cause.
            if said.is_none() && !line.starts_with("error: test failed, to rerun pass ") {
                said = Some(err[0].to_owned());
            }
        }
    }
    let words = said?;
    let line = match where_at {
        Some(at) => format!("{words} ({at})"),
        None => words,
    };
    Some(line.chars().take(MAX_CHARS).collect())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TestSummary {
    pub(super) ran: usize,
    pub(super) failed: usize,
    pub(super) line: String,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
}

/// The program a trimmed `Running ... (<exe>)` line names: what one `test result:` line counts. Empty for `Doc-tests` and
/// for a `Running` line of no other form.
fn cargo_program(trimmed: &str) -> String {
    trimmed.strip_prefix("Running ").and_then(|rest| rest.rsplit_once(" (")).map(|(_, exe)| exe.trim_end_matches(')').to_owned()).unwrap_or_default()
}

/// Extract the Cargo crate (or fallback target) name from a trimmed `Running ... (<exe>)` or `Doc-tests <crate>` line.
fn cargo_crate_name(trimmed: &str) -> Option<String> {
    if let Some(rest) = trimmed.strip_prefix("Doc-tests ") {
        let name = rest.split_whitespace().next()?;
        return (!name.is_empty()).then(|| name.to_owned());
    }
    let after_running = trimmed.strip_prefix("Running ")?;
    let (src_part, exe_part) = after_running.rsplit_once(" (")?;
    let exe = exe_part.strip_suffix(')')?;
    // Fab per-crate build dir layout: .../build/<crate>/<hash>/out/<bin>
    if let Some((_, after_build)) = exe.rsplit_once("/build/") {
        if let Some((crate_name, _)) = after_build.split_once('/') {
            if !crate_name.is_empty() { return Some(crate_name.to_owned()); }
        }
    }
    // Workspace source path: e.g. `crates/fleetd-fab/tests/suite.rs` or `unittests crates/fleetd-fab/src/lib.rs`
    let src = src_part.rsplit(' ').next().unwrap_or(src_part);
    for marker in ["/src/", "/tests/", "/benches/", "/examples/"] {
        if let Some((prefix, _)) = src.split_once(marker) {
            if let Some(dir) = prefix.rsplit('/').next().filter(|d| !d.is_empty() && *d != "." && *d != "..") {
                return Some(dir.to_owned());
            }
        }
    }
    // Standard target/<profile>/deps/<bin>-<hexhash>
    let base = exe.rsplit('/').next().unwrap_or(exe);
    let base = base.strip_suffix(".exe").unwrap_or(base);
    let stripped = match base.rsplit_once('-') {
        Some((stem, hash)) if !stem.is_empty() && hash.len() >= 8 && hash.bytes().all(|b| b.is_ascii_hexdigit()) => stem,
        _ => base,
    };
    (!stripped.is_empty()).then(|| stripped.to_owned())
}

fn cargo_target_from_running(trimmed: &str) -> Option<String> {
    if trimmed.starts_with("Doc-tests ") {
        return Some("--doc".to_owned());
    }
    let after_running = trimmed.strip_prefix("Running ")?;
    let (src_part, _) = after_running.rsplit_once(" (")?;
    let src = src_part.rsplit(' ').next().unwrap_or(src_part);
    if src == "src/lib.rs" || src.ends_with("/src/lib.rs") {
        return Some("--lib".to_owned());
    }
    for (marker, flag) in [
        ("src/bin/", "--bin"),
        ("/src/bin/", "--bin"),
        ("tests/", "--test"),
        ("/tests/", "--test"),
        ("benches/", "--bench"),
        ("/benches/", "--bench"),
        ("examples/", "--example"),
        ("/examples/", "--example"),
    ] {
        let rest = if marker.starts_with('/') {
            src.rsplit_once(marker).map(|(_, r)| r)
        } else {
            src.strip_prefix(marker)
        };
        if let Some(stem) = rest.and_then(|r| r.strip_suffix(".rs")).filter(|s| !s.is_empty() && !s.contains('/')) {
            return Some(format!("{flag} {stem}"));
        }
    }
    None
}

fn target_suite_name(crate_name: Option<&str>, target: Option<&str>) -> Option<String> {
    match target? {
        "--lib" | "--doc" => crate_name.map(|c| c.replace('-', "_")),
        t => ["--test ", "--bin ", "--bench ", "--example "]
            .iter()
            .find_map(|p| t.strip_prefix(p))
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
    }
}

fn parse_cargo_rerun_hint(hint: &str) -> (Option<String>, Option<String>) {
    let words: Vec<&str> = hint.split_whitespace().collect();
    let (crate_name, rest) = match words.as_slice() {
        ["-p", pkg, rest @ ..] => (Some((*pkg).to_owned()), rest),
        all => (None, all),
    };
    let target = match rest {
        ["--lib"] => Some("--lib".to_owned()),
        ["--doc"] => Some("--doc".to_owned()),
        [flag @ ("--test" | "--bin" | "--bench" | "--example"), name] => Some(format!("{flag} {name}")),
        _ => None,
    };
    (crate_name, target)
}

fn is_plain_test_id(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_:./-".contains(&b))
}

/// Extracts failed Cargo, Go, unittest and pytest test names from a finished job's log (up to `MAX_RED_TESTS`).
/// Ignores nested
/// child `cargo test` output inside `---- <test> stdout ----`, and collapses Go parent containers
/// (`TestSuites`, `TestParent`) to their failing leaf subtests.
pub(crate) fn extract_red_tests(tail: &[u8], cut: bool) -> Vec<RedTest> {
    static COLOUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    static CARGO_FAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^test ([^ ]+) (?:- should panic )?\.\.\. FAILED$").unwrap());
    static CARGO_TERSE_FAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^([^ ]+) --- FAILED$").unwrap());
    static CARGO_RESULT_FAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^test result: FAILED\. [0-9]+ passed; ([0-9]+) failed").unwrap());
    static CARGO_RERUN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^error: test failed, to rerun pass `([^`]+)`$").unwrap());
    static GO_FAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*--- FAIL: ([^\s]+)(?: \([0-9.]+s\))?$").unwrap());
    static GO_PKG_FAIL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^FAIL\t([^\t]+)\t").unwrap());
    static GO_PKG_OK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^ok  ?\t[^\t]+\t").unwrap());
    // Read only under unittest's own rule of `=`, and pytest's only in its short summary: a printed line that looks like
    // either names nothing.
    static UNITTEST_FAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:FAIL|ERROR): (\S+) \(([^()\s]+)\)(?: .*)?$").unwrap());
    static PYTEST_FAIL: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^(?:FAILED|ERROR) (\S+?)::(.+?)(?: - .*)?$").unwrap());

    let text = String::from_utf8_lossy(tail);
    let text = COLOUR.replace_all(&text, "");
    let mut out: Vec<RedTest> = Vec::new();
    let push_unique = |out: &mut Vec<RedTest>, item: RedTest| {
        if out.len() < MAX_RED_TESTS && !out.contains(&item) {
            out.push(item);
        }
    };
    let flush_cargo = |out: &mut Vec<RedTest>,
                       pending: &mut Option<(Option<String>, Option<String>, Vec<String>)>,
                       hint_crate: Option<String>,
                       hint_target: Option<String>| {
        let Some((ic, it, tests)) = pending.take() else { return };
        let crate_name = hint_crate.or(ic);
        let target = hint_target.or(it);
        let suite = target_suite_name(crate_name.as_deref(), target.as_deref());
        for test in tests {
            push_unique(
                out,
                RedTest::Cargo {
                    crate_name: crate_name.clone(),
                    target: target.clone(),
                    suite: suite.clone(),
                    test,
                },
            );
        }
    };
    let flush_go = |out: &mut Vec<RedTest>, go_pending: &mut Vec<String>, package: String| {
        if go_pending.is_empty() {
            return;
        }
        let snapshot = std::mem::take(go_pending);
        for test in &snapshot {
            let prefix = format!("{test}/");
            if snapshot.iter().any(|other| other.starts_with(&prefix)) {
                continue;
            }
            push_unique(
                out,
                RedTest::Go {
                    package: package.clone(),
                    test: test.clone(),
                },
            );
        }
    };

    let mut inferred_crate: Option<String> = None;
    let mut inferred_target: Option<String> = None;
    let mut seen_failed: Vec<String> = Vec::new();
    let mut listed_failed: Vec<String> = Vec::new();
    let mut pending_test: Option<String> = None;
    let mut in_stdout = false;
    let mut listing = false;
    let mut pending_target_reds: Option<(Option<String>, Option<String>, Vec<String>)> = None;
    let mut go_pending: Vec<String> = Vec::new();
    let (mut after_rule, mut pytest_summary) = (false, false);

    for raw in text.lines().skip(usize::from(cut)) {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        let ruled = std::mem::replace(&mut after_rule, line.len() == 70 && line.bytes().all(|b| b == b'='));
        if line.starts_with("=====") {
            pytest_summary = line.contains(" short test summary info ");
        }
        if !in_stdout {
            if let Some(c) = UNITTEST_FAIL.captures(line).filter(|_| ruled) {
                // Since 3.11 the parentheses end with the test's own name.
                let suite = c[2].strip_suffix(&c[1]).and_then(|s| s.strip_suffix('.')).unwrap_or(&c[2]);
                push_unique(&mut out, RedTest::Python { suite: suite.to_owned(), test: c[1].to_owned() });
                continue;
            }
            if let Some(c) = PYTEST_FAIL.captures(line).filter(|_| pytest_summary) {
                push_unique(&mut out, RedTest::Python { suite: c[1].to_owned(), test: c[2].to_owned() });
                continue;
            }
        }
        if let Some(crate_name) = cargo_crate_name(trimmed) {
            flush_cargo(&mut out, &mut pending_target_reds, None, None);
            inferred_crate = Some(crate_name);
            inferred_target = cargo_target_from_running(trimmed);
            seen_failed.clear();
            listed_failed.clear();
            pending_test = None;
            in_stdout = false;
            listing = false;
            continue;
        }
        if line.starts_with("---- ") && line.ends_with(" stdout ----") {
            in_stdout = true;
            listing = false;
            continue;
        }
        if line == "failures:" {
            listing = true;
            listed_failed.clear();
            continue;
        }
        if listing {
            if let Some(rest) = line.strip_prefix("    ") {
                if !rest.is_empty() && !rest.contains(' ') && is_plain_test_id(rest) {
                    if !in_stdout || seen_failed.is_empty() || seen_failed.iter().any(|s| s == rest) {
                        in_stdout = false;
                        if !listed_failed.iter().any(|s| s == rest) {
                            listed_failed.push(rest.to_owned());
                        }
                    }
                    continue;
                }
            }
            if !line.is_empty() {
                listing = false;
            }
        }
        if !in_stdout {
            if let Some(c) = CARGO_FAIL.captures(line).or_else(|| CARGO_TERSE_FAIL.captures(line)) {
                let name = &c[1];
                if is_plain_test_id(name) && !seen_failed.iter().any(|s| s == name) {
                    seen_failed.push(name.to_owned());
                }
                pending_test = None;
                continue;
            }
            if let Some(rest) = line.strip_prefix("test ").and_then(|s| s.strip_suffix(" ...")) {
                if !rest.contains(' ') && is_plain_test_id(rest) {
                    pending_test = Some(rest.to_owned());
                    continue;
                }
            }
            if line == "ok" {
                pending_test = None;
                continue;
            }
            if line == "FAILED" {
                if let Some(name) = pending_test.take() {
                    if !seen_failed.iter().any(|s| s == &name) {
                        seen_failed.push(name);
                    }
                }
                continue;
            }
            if let Some(c) = CARGO_RESULT_FAIL.captures(line) {
                let failed_count: usize = c[1].parse().unwrap_or(0);
                flush_cargo(&mut out, &mut pending_target_reds, None, None);
                let chosen = if !listed_failed.is_empty() && listed_failed.len() == failed_count {
                    std::mem::take(&mut listed_failed)
                } else if !seen_failed.is_empty() && seen_failed.len() == failed_count {
                    std::mem::take(&mut seen_failed)
                } else if !listed_failed.is_empty() {
                    std::mem::take(&mut listed_failed)
                } else {
                    std::mem::take(&mut seen_failed)
                };
                if !chosen.is_empty() {
                    pending_target_reds = Some((inferred_crate.clone(), inferred_target.clone(), chosen));
                }
                seen_failed.clear();
                listed_failed.clear();
                listing = false;
                pending_test = None;
                continue;
            }
            if let Some(c) = CARGO_RERUN.captures(line) {
                let (hc, ht) = parse_cargo_rerun_hint(&c[1]);
                flush_cargo(&mut out, &mut pending_target_reds, hc, ht);
                continue;
            }
            if let Some(c) = GO_FAIL.captures(line) {
                let name = &c[1];
                if is_plain_test_id(name) && !go_pending.iter().any(|s| s == name) {
                    go_pending.push(name.to_owned());
                }
                continue;
            }
            if GO_PKG_OK.is_match(line) {
                go_pending.clear();
                continue;
            }
            if let Some(c) = GO_PKG_FAIL.captures(line) {
                flush_go(&mut out, &mut go_pending, c[1].trim().to_owned());
                continue;
            }
        }
    }
    flush_cargo(&mut out, &mut pending_target_reds, None, None);
    flush_go(&mut out, &mut go_pending, String::new());
    out
}

fn is_rustc_error_code(code: &str) -> bool {
    code.len() == 5 && code.starts_with('E') && code[1..].bytes().all(|b| b.is_ascii_digit())
}

/// Extracts Cargo `--message-format=json` Clippy/lint warning spans from a failed job's log.
/// Returns `None` when the log holds no `compiler-message` JSON lines; returns `Some(vec![])` when
/// any compiler error (`error[E....]` or uncoded primary-span error) is present; otherwise returns
/// up to `MAX_CLIPPY_WARNINGS` unique `(file, line, code)` entries.
pub(crate) fn extract_clippy_warnings(tail: &[u8], cut: bool) -> Option<Vec<ClippyWarning>> {
    let text = String::from_utf8_lossy(tail);
    let mut saw_compiler_msg = false;
    let mut has_compile_err = false;
    let mut out: Vec<ClippyWarning> = Vec::new();
    for raw in text.lines().skip(usize::from(cut)) {
        let line = raw.trim();
        if !line.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<serde_json::Value>(line) else {
            continue;
        };
        if v.get("reason").and_then(serde_json::Value::as_str) != Some("compiler-message") {
            continue;
        }
        saw_compiler_msg = true;
        let msg = &v["message"];
        let level = msg.get("level").and_then(serde_json::Value::as_str).unwrap_or("");
        let code = msg
            .get("code")
            .and_then(|c| c.get("code"))
            .and_then(serde_json::Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty());
        let rendered = msg.get("rendered").and_then(serde_json::Value::as_str).unwrap_or("");
        let primary_spans: Vec<(&str, u64)> = msg
            .get("spans")
            .and_then(serde_json::Value::as_array)
            .into_iter()
            .flatten()
            .filter(|s| s.get("is_primary").and_then(serde_json::Value::as_bool) == Some(true))
            .filter_map(|s| {
                let file = s.get("file_name").and_then(serde_json::Value::as_str).filter(|f| !f.is_empty())?;
                let ln = s.get("line_start").and_then(serde_json::Value::as_u64).filter(|&n| n > 0)?;
                Some((file, ln))
            })
            .collect();
        if code.is_some_and(is_rustc_error_code)
            || rendered.contains("error[E")
            || ((level == "error" || level.starts_with("error:")) && code.is_none() && !primary_spans.is_empty())
        {
            has_compile_err = true;
            continue;
        }
        if !(level == "warning" || level == "error" || level.starts_with("error:")) {
            continue;
        }
        let Some(lint) = code else { continue };
        for (file, line_no) in primary_spans {
            let item = ClippyWarning {
                file: file.to_owned(),
                line: line_no,
                code: lint.to_owned(),
            };
            if out.len() < MAX_CLIPPY_WARNINGS && !out.contains(&item) {
                out.push(item);
            }
        }
    }
    if !saw_compiler_msg {
        return None;
    }
    if has_compile_err {
        return Some(Vec::new());
    }
    Some(out)
}

/// Merge a crate count into an insertion-ordered list, collapsing Cargo's `foo_bar` (lib/doc-tests) into `foo-bar`.
fn add_unit_count(units: &mut Vec<(String, usize)>, name: String, count: usize) {
    if let Some((_, n)) = units.iter_mut().find(|(k, _)| *k == name) {
        *n += count;
        return;
    }
    let hyphen = name.replace('_', "-");
    if hyphen != name {
        if let Some((_, n)) = units.iter_mut().find(|(k, _)| *k == hyphen) {
            *n += count;
            return;
        }
    }
    let under = name.replace('-', "_");
    if under != name {
        if let Some((k, n)) = units.iter_mut().find(|(k, _)| *k == under) {
            *k = name;
            *n += count;
            return;
        }
    }
    units.push((name, count));
}

/// How many tests a run held: those it ran and those its filter left out (`with_empty_filter` reads the same line).
fn ran_word(ran: usize, of: Option<usize>, unit_many: &str) -> String {
    match of.filter(|&all| all > ran) {
        Some(all) => format!("{ran} of {all} {unit_many}"),
        None => plural(ran, "test", unit_many),
    }
}

fn format_unit_summary(units: &[(String, usize)], unnamed_ran: usize, total_ran: usize, unit_one: &str, unit_many: &str, of: Option<usize>) -> String {
    let nonzero: Vec<&(String, usize)> = units.iter().filter(|(_, n)| *n > 0).collect();
    let zero_count = units.iter().filter(|(_, n)| *n == 0).count();
    if nonzero.is_empty() && unnamed_ran == 0 {
        return match units.len() {
            0 => plural(0, "test", "tests"),
            1 => format!("0 tests in {}", units[0].0),
            n => format!("0 tests in {}", plural(n, unit_one, unit_many)),
        };
    }
    let mut out = if unnamed_ran > 0 {
        let mut s = ran_word(total_ran, of, "tests");
        if !nonzero.is_empty() && nonzero.len() <= 4 {
            let parts: Vec<String> = nonzero.iter().map(|(c, n)| format!("{n} in {c}")).collect();
            s.push_str(&format!(" ({})", parts.join(", ")));
        }
        s
    } else if nonzero.len() <= 5 {
        let mut parts = Vec::with_capacity(nonzero.len());
        for (i, (c, n)) in nonzero.iter().enumerate() {
            if i == 0 {
                parts.push(format!("{} in {c}", ran_word(*n, of, "tests")));
            } else {
                parts.push(format!("{n} in {c}"));
            }
        }
        parts.join(", ")
    } else {
        format!("{} across {}", ran_word(total_ran, of, "tests"), plural(nonzero.len(), unit_one, unit_many))
    };
    if zero_count > 0 {
        out.push_str(&format!("; 0 in {}", plural(zero_count, unit_one, unit_many)));
    }
    out
}

pub(super) fn test_summary(tail: &[u8], cut: bool) -> Option<TestSummary> {
    static COLOUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    let text = String::from_utf8_lossy(tail);
    let text = COLOUR.replace_all(&text, "");
    test_summary_text(&text, cut)
}

pub(super) fn summary_for_exit(summary: Option<TestSummary>, exit_code: i32, zero_tests_failed: bool) -> Option<String> {
    let summary = summary?;
    if zero_tests_failed {
        return Some(summary.line);
    }
    if exit_code == 0 && summary.failed > 0 {
        return Some(format!("log count contradicts exit 0 (parsed: {}); going by exit 0", summary.line));
    }
    if exit_code != 0 && summary.failed == 0 && summary.ran > 0 {
        return Some(format!("log count contradicts exit {exit_code} (parsed: {}, 0 failed); going by exit {exit_code}", summary.line));
    }
    Some(summary.line)
}

/// Parse Python `unittest` closing status line (`OK`, `NO TESTS RAN`, `OK (skipped=1)`,
/// `FAILED (failures=1, errors=2, skipped=1)`) into `(failed, skipped)`.
fn parse_unittest_status(line: &str) -> Option<(usize, usize)> {
    if line == "OK" || line == "NO TESTS RAN" {
        return Some((0, 0));
    }
    let (is_failed, rest) = if let Some(inner) = line.strip_prefix("OK (").and_then(|s| s.strip_suffix(')')) {
        (false, inner)
    } else if let Some(inner) = line.strip_prefix("FAILED (").and_then(|s| s.strip_suffix(')')) {
        (true, inner)
    } else {
        return None;
    };
    let mut failed = 0usize;
    let mut skipped = 0usize;
    let mut any = false;
    for part in rest.split(", ") {
        let (k, v) = part.split_once('=')?;
        let n: usize = v.parse().ok()?;
        any = true;
        match k {
            "failures" | "errors" | "unexpected successes" => failed += n,
            "skipped" => skipped += n,
            "expected failures" => {}
            _ => return None,
        }
    }
    if !any {
        return None;
    }
    if is_failed && failed == 0 {
        failed = 1;
    }
    Some((failed, skipped))
}

fn test_summary_text(text: &str, cut: bool) -> Option<TestSummary> {
    static CARGO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^test result: (?:ok|FAILED)\. ([0-9]+) passed; ([0-9]+) failed").unwrap());
    static UNITTEST_RAN: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^Ran ([0-9]+) tests? in [0-9]+(?:\.[0-9]+)?s$").unwrap());
    static GO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^--- (PASS|FAIL): ").unwrap());
    static GO_PKG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(ok|FAIL)\s+(\S+)\s+(.*)$").unwrap());
    static GO_EMPTY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[no tests to run\]").unwrap());

    let mut programs: Vec<(Option<String>, Option<(usize, usize)>)> = if cut { vec![(None, None)] } else { Vec::new() };
    let mut current: Option<usize> = cut.then_some(0);
    static ENDED: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^test result: \w+\. ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored; ([0-9]+) measured; ([0-9]+) filtered out").unwrap());
    let mut exe = String::new();
    let mut held_by_program: BTreeMap<String, usize> = BTreeMap::new();

    let mut go_pkgs: Vec<(String, usize)> = Vec::new();
    let (mut go_ran, mut go_failed, mut go_pending_ran, mut go_nonverbose_ok, mut saw_go) = (0usize, 0usize, 0usize, 0usize, false);
    let mut last_cargo_line: Option<usize> = None;
    let mut last_go_line: Option<usize> = None;
    let mut last_unittest: Option<(usize, usize, usize, usize)> = None;
    let mut unittests_after_last_run: Vec<(usize, usize, usize)> = Vec::new();
    let lines: Vec<&str> = text.lines().skip(usize::from(cut)).map(str::trim_end).collect();
    let part = text.lines().any(|l| l.starts_with(crate::reds_first::AGAIN_LINE) || l.starts_with(crate::reds_first::NO_TEST_RAN));

    for (idx, &line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if let Some(c) = ENDED.captures(line) {
            let held: usize = (1..=5).filter_map(|i| c.get(i)).filter_map(|m| m.as_str().parse::<usize>().ok()).sum();
            held_by_program.insert(exe.clone(), held);
        }
        if let Some(crate_name) = cargo_crate_name(trimmed) {
            current = Some(programs.len());
            programs.push((Some(crate_name), None));
            exe = cargo_program(trimmed);
            continue;
        }
        if let Some(c) = CARGO.captures(line) {
            let passed: usize = c[1].parse().unwrap_or(0);
            let failed: usize = c[2].parse().unwrap_or(0);
            let n = passed + failed;
            last_cargo_line = Some(idx);
            match current {
                Some(i) => programs[i].1 = Some((n, failed)),
                None => programs.push((None, Some((n, failed)))),
            }
            continue;
        }
        if let Some(c) = UNITTEST_RAN.captures(line) {
            let ran: usize = c[1].parse().unwrap_or(0);
            let status_at = match lines.get(idx + 1).copied() {
                Some("") => lines.get(idx + 2).copied().map(|s| (idx + 2, s)),
                Some(s) => Some((idx + 1, s)),
                None => None,
            };
            if let Some((end_idx, status_line)) = status_at {
                if let Some((u_failed, u_skipped)) = parse_unittest_status(status_line) {
                    if let Some((prev_ran, prev_failed, prev_skipped, _)) = last_unittest {
                        unittests_after_last_run.push((prev_ran, prev_failed, prev_skipped));
                    }
                    last_unittest = Some((ran, u_failed, u_skipped, end_idx));
                }
            }
            continue;
        }
        if let Some(c) = GO.captures(trimmed) {
            saw_go = true;
            last_go_line = Some(idx);
            go_pending_ran += 1;
            go_ran += 1;
            if &c[1] == "FAIL" { go_failed += 1; }
            continue;
        }
        if let Some(c) = GO_PKG.captures(line) {
            let pkg = c[2].to_owned();
            let rest = &c[3];
            if GO_EMPTY.is_match(rest) {
                saw_go = true;
                last_go_line = Some(idx);
                add_unit_count(&mut go_pkgs, pkg, 0);
                go_pending_ran = 0;
            } else if go_pending_ran > 0 {
                saw_go = true;
                last_go_line = Some(idx);
                add_unit_count(&mut go_pkgs, pkg, go_pending_ran);
                go_pending_ran = 0;
            } else if &c[1] == "ok" {
                go_nonverbose_ok += 1;
            }
            continue;
        }
        if GO_EMPTY.is_match(line) {
            saw_go = true;
            last_go_line = Some(idx);
        }
    }

    if let Some((u_ran, u_failed, u_skipped, u_end)) = last_unittest {
        if last_cargo_line.is_none_or(|c| u_end > c) && last_go_line.is_none_or(|g| u_end > g) {
            let nested = last_cargo_line.is_some() || last_go_line.is_some();
            let (e_ran, e_failed, e_skipped): (usize, usize, usize) = if nested {
                (0, 0, 0)
            } else {
                unittests_after_last_run.iter().fold((0, 0, 0), |(r, f, s), (er, ef, es)| (r + er, f + ef, s + es))
            };
            let u_ran = u_ran + e_ran;
            let u_failed = u_failed + e_failed;
            let u_skipped = u_skipped + e_skipped;
            let suites = if nested { 1 } else { unittests_after_last_run.len() + 1 };
            let line = if suites > 1 {
                let head = if cut { format!("at least {} in {suites} suites", plural(u_ran, "test", "tests")) } else { format!("{} in {suites} suites", plural(u_ran, "test", "tests")) };
                if cut { format!("{head}, the log's start was not read") } else { head }
            } else {
                plural(u_ran, "test", "tests")
            };
            // A green count never says "failed": the door reads that word as red (fleetd-gates own_red.rs).
            let line = match (u_failed, u_skipped) {
                (0, 0) => line,
                (0, skipped) => format!("{line}, {skipped} skipped"),
                (failed, 0) => format!("{line} ({failed} failed)"),
                (failed, skipped) => format!("{line}, {failed} failed, {skipped} skipped"),
            };
            return Some(TestSummary { ran: u_ran, failed: u_failed, line });
        }
    }

    let mut cargo_crates: Vec<(String, usize)> = Vec::new();
    let (mut cargo_ran, mut cargo_failed, mut unnamed_cargo_ran, mut saw_cargo) = (0usize, 0usize, 0usize, false);
    for (name, counts) in programs {
        let Some((n, f)) = counts else { continue };
        saw_cargo = true;
        cargo_ran += n;
        cargo_failed += f;
        match name {
            Some(name) => add_unit_count(&mut cargo_crates, name, n),
            None => unnamed_cargo_ran += n,
        }
    }

    if !saw_cargo && !saw_go { return None; }
    // Non-verbose `go test` had another package pass without `-v`, so a sibling `[no tests to run]` is not a 0-test run.
    if !saw_cargo && go_ran == 0 && go_nonverbose_ok > 0 { return None; }

    let total_ran = cargo_ran + go_ran;
    // Another runner `test_summary` does not count (unittest, pytest, node --test, cargo bench) ran tests beside a 0 here.
    if total_ran == 0 && other_tests_ran(text) { return None; }
    let total_failed = cargo_failed + go_failed;
    let (of, tail) = if part && saw_cargo && !saw_go { (Some(held_by_program.values().sum()), format!(", those of what you changed; all: {}", crate::reds_first::WHOLE)) } else { (None, String::new()) };
    let mut line = if saw_cargo && !saw_go {
        format_unit_summary(&cargo_crates, unnamed_cargo_ran, cargo_ran, "crate", "crates", of)
    } else if saw_go && !saw_cargo {
        format_unit_summary(&go_pkgs, go_pending_ran, go_ran, "package", "packages", None)
    } else {
        plural(total_ran, "test", "tests")
    };
    line.push_str(&tail);
    // Part of the log was not read: the count is a floor, and no crate can be said to have run 0.
    if cut {
        line = format!("at least {}", plural(total_ran, "test", "tests"));
    }
    if total_failed > 0 {
        line.push_str(&format!(" ({total_failed} failed)"));
    }
    if cut {
        line.push_str(", the log's start was not read");
    }
    let unrun: BTreeMap<&str, &str> = text.lines().filter_map(|l| l.strip_prefix("land-skip: ")?.trim_end().split_once(' ')).collect();
    if !unrun.is_empty() {
        let mut named: Vec<String> = unrun.iter().take(3).map(|(test, needs)| format!("{test} ({needs})").chars().take(MAX_CHARS).collect()).collect();
        if unrun.len() > named.len() { named.push(format!("{} more in the log", unrun.len() - named.len())); }
        line.push_str(&format!(", {} did not run here: {}", unrun.len(), named.join("; ")));
    }
    Some(TestSummary { ran: total_ran, failed: total_failed, line })
}

/// Verdict read off the end of an exit-0 job's log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct LogSays {
    pub(super) reason: String,
    pub(super) failed: bool,
    /// True when `ran == Some(0)` with no opt-out (`red on purpose: NAME`): fails `kind == "TEST"` jobs,
    /// while non-TEST jobs stay advisory.
    pub(super) zero_tests_fail: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(super) enum NodeTestCommand {
    /// Direct `node --test ...` or a shell script with only fail-fast non-test setup before `node --test` and no pipes,
    /// `||`, subshells, or other runners. Any non-`node --test` red tally before `node --test`'s own green closing
    /// summary block came from a fixture inside it.
    Exclusive,
    /// Single wrapper command (e.g. `pnpm test:shards`, or a direct `log_says` call with no argv): a fixture red tally
    /// is answered only when bracketed inside one `node --test` run (`✔`/`▶`/`TAP` before it, green `node --test`
    /// closing block after it, and no summary block in between).
    #[default]
    Wrapper,
    /// A compound command with `;`/`|`/`||`/subshells, or another test runner (`vitest`, `jest`, `pytest`, `cargo`, ...):
    /// never silence an earlier runner's red tally.
    Other,
}

fn strip_wrappers<'a>(mut words: &'a [&'a str]) -> &'a [&'a str] {
    loop {
        let Some((&word, tail)) = words.split_first() else { return words };
        if crate::kind_identity::is_assign(word) {
            words = tail;
            continue;
        }
        let name = fleetd_infra::shell::basename(word);
        if !matches!(name, "env" | "exec" | "time" | "nohup" | "command" | "nice" | "ionice" | "stdbuf" | "timeout") {
            return words;
        }
        if name == "command" && tail.first().is_some_and(|a| matches!(*a, "-v" | "-V")) {
            return &[];
        }
        let mut rest = tail;
        while let Some(&opt) = rest.first().filter(|a| a.starts_with('-')) {
            if opt == "--" { rest = &rest[1..]; break; }
            let takes_val = match name {
                "env" => matches!(opt, "-u" | "-C" | "--unset" | "--chdir"),
                "timeout" => matches!(opt, "-k" | "-s" | "--kill-after" | "--signal"),
                "nice" => opt == "-n",
                "ionice" => matches!(opt, "-c" | "-n"),
                "stdbuf" => matches!(opt, "-i" | "-o" | "-e"),
                "exec" => opt == "-a",
                _ => false,
            };
            rest = rest.get(if takes_val { 2.. } else { 1.. }).unwrap_or_default();
        }
        if name == "timeout" { rest = rest.get(1..).unwrap_or_default(); }
        words = rest;
    }
}

fn is_node_test_invocation(words: &[&str]) -> bool {
    let Some((&prog, args)) = words.split_first() else { return false };
    if fleetd_infra::shell::basename(prog) != "node" { return false; }
    let (mut i, mut has_test) = (0, false);
    while let Some(&a) = args.get(i) {
        if a == "--" { break; }
        if matches!(a, "-e" | "--eval" | "-p" | "--print") { return false; }
        if a == "--test" { has_test = true; i += 1; continue; }
        if matches!(
            a,
            "-r" | "--require" | "--import" | "-C" | "--conditions" | "--loader" | "--experimental-loader"
                | "--test-name-pattern" | "--test-reporter" | "--test-reporter-destination"
                | "--test-concurrency" | "--test-shard" | "--test-timeout" | "--test-global-setup"
                | "--env-file" | "--env-file-if-exists" | "--max-old-space-size"
        ) {
            i += 2;
            continue;
        }
        if a.starts_with('-') { i += 1; continue; }
        break;
    }
    has_test
}

fn is_safe_node_test_setup(words: &[&str]) -> bool {
    let Some((&prog, args)) = words.split_first() else { return true };
    let base = fleetd_infra::shell::basename(prog);
    if matches!(
        base,
        "set" | "shopt" | "cd" | "pushd" | "popd" | "export" | "unset" | "umask" | "ulimit" | "mkdir" | "rm"
            | "rmdir" | "cp" | "mv" | "ln" | "touch" | "chmod" | "true" | ":" | "test" | "[" | "[[" | "echo"
            | "printf" | "pwd" | "which" | "git" | "corepack"
    ) {
        return true;
    }
    matches!(base, "pnpm" | "npm" | "yarn" | "bun")
        && args.iter().find(|a| !a.starts_with('-')).is_some_and(|v| matches!(*v, "install" | "i" | "ci" | "build"))
}

fn is_other_test_runner(words: &[&str]) -> bool {
    let Some((&prog, args)) = words.split_first() else { return false };
    let base = fleetd_infra::shell::basename(prog);
    if matches!(base, "vitest" | "jest" | "pytest" | "py.test" | "playwright" | "mocha" | "ava" | "cargo" | "go" | "python" | "python3")
        || base.starts_with("python3.")
    {
        return true;
    }
    matches!(base, "npx" | "pnpx" | "pnpm" | "npm" | "yarn" | "bun")
        && args.iter().any(|a| matches!(fleetd_infra::shell::basename(a), "vitest" | "jest" | "playwright" | "mocha" | "ava"))
}

fn shell_inline_script<'a>(args: &'a [&'a str]) -> Option<(bool, &'a str)> {
    let (mut i, mut inline, mut set_e) = (0, false, false);
    while let Some(&a) = args.get(i).filter(|a| a.len() > 1 && a.starts_with(['-', '+'])) {
        if a == "--" { i += 1; break; }
        let minus = a.starts_with('-');
        if !a.starts_with("--") {
            let flags = &a[1..];
            if minus && flags.contains('n') { return None; }
            if minus && flags.contains('c') { inline = true; }
            if flags.contains('e') { set_e = minus; }
            if flags.ends_with(['o', 'O']) {
                if args.get(i + 1).copied() == Some("errexit") { set_e = minus; }
                i += 2;
                continue;
            }
        }
        i += 1;
    }
    inline.then(|| args.get(i).map(|&s| (set_e, s))).flatten()
}

pub(super) fn node_test_command(argv: &[String]) -> NodeTestCommand {
    if argv.is_empty() { return NodeTestCommand::Wrapper; }
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let rest = strip_wrappers(&words);
    let Some((&prog, args)) = rest.split_first() else { return NodeTestCommand::Wrapper };
    if is_node_test_invocation(rest) { return NodeTestCommand::Exclusive; }
    if matches!(fleetd_infra::shell::basename(prog), "sh" | "bash" | "dash" | "zsh" | "ksh" | "ash") {
        let Some((mut set_e, script)) = shell_inline_script(args) else { return NodeTestCommand::Wrapper };
        let Some(tokens) = crate::compiler_use::tokenize_shell(script) else { return NodeTestCommand::Other };
        let (mut segments, mut cur, mut skip): (Vec<(Vec<String>, Option<String>)>, Vec<String>, bool) = (Vec::new(), Vec::new(), false);
        for (tok, operator) in tokens {
            if skip { skip = false; continue; }
            if operator {
                if matches!(tok.as_str(), "|" | "|&" | "||" | "&" | "(" | ")" | ";;") {
                    return NodeTestCommand::Other;
                }
                if matches!(tok.as_str(), ";" | "&&" | "\n") {
                    segments.push((std::mem::take(&mut cur), Some(tok)));
                } else if tok.bytes().all(|b| matches!(b, b'<' | b'>' | b'&')) && (tok.contains('<') || tok.contains('>')) {
                    skip = true;
                }
            } else {
                cur.push(tok);
            }
        }
        segments.push((cur, None));
        let (mut saw_node_test, mut all_exclusive, mut has_other, mut non_empty) = (false, true, false, 0usize);
        let mut pending_non_failfast = false;
        for (cmd, sep_after) in &segments {
            let cmd_words: Vec<&str> = cmd.iter().map(String::as_str).collect();
            let stripped = strip_wrappers(&cmd_words);
            if !stripped.is_empty() {
                if non_empty > 0 && pending_non_failfast { return NodeTestCommand::Other; }
                non_empty += 1;
                if stripped[0] == "set" {
                    let mut k = 1;
                    while let Some(&flag) = stripped.get(k) {
                        if flag == "--" { break; }
                        let minus = flag.starts_with('-');
                        let plus = flag.starts_with('+');
                        if (minus || plus) && flag.len() > 1 && !flag.starts_with("--") && !flag.starts_with("++") {
                            let body = &flag[1..];
                            if body.contains('e') { set_e = minus; }
                            if body.ends_with(['o', 'O']) {
                                if stripped.get(k + 1).copied() == Some("errexit") { set_e = minus; }
                                k += 2;
                                continue;
                            }
                        }
                        k += 1;
                    }
                }
                if is_node_test_invocation(stripped) {
                    saw_node_test = true;
                } else if !is_safe_node_test_setup(stripped) {
                    all_exclusive = false;
                    if is_other_test_runner(stripped) { has_other = true; }
                }
                pending_non_failfast = false;
            }
            if let Some(sep) = sep_after.as_deref() {
                if matches!(sep, ";" | "\n") && !set_e { pending_non_failfast = true; }
            }
        }
        if has_other { return NodeTestCommand::Other; }
        if saw_node_test && all_exclusive { return NodeTestCommand::Exclusive; }
        return NodeTestCommand::Wrapper;
    }
    if is_other_test_runner(rest) { NodeTestCommand::Other } else { NodeTestCommand::Wrapper }
}

fn parse_node_summary_kv<'a>(line: &'a str, prefix: &str) -> Option<(&'a str, &'a str)> {
    let (k, v) = line.strip_prefix(prefix)?.split_once(' ')?;
    match k {
        "tests" | "suites" | "pass" | "fail" | "cancelled" | "skipped" | "todo"
            if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()) => Some((k, v)),
        "duration_ms"
            if !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit() || b == b'.') && v.bytes().any(|b| b.is_ascii_digit()) => Some((k, v)),
        _ => None,
    }
}

fn is_node_test_progress(line: &str) -> bool {
    let t = line.trim_start();
    if let Some(rest) = t.strip_prefix("✔ ").and_then(|s| s.strip_suffix("ms)")) {
        if let Some((_, dur)) = rest.rsplit_once('(') {
            return !dur.is_empty() && dur.bytes().all(|b| b.is_ascii_digit() || b == b'.') && dur.bytes().any(|b| b.is_ascii_digit());
        }
    }
    if t.starts_with("▶ ") || line == "TAP version 13" || t.starts_with("# Subtest: ") { return true; }
    t.strip_prefix("ok ").and_then(|r| r.split_once(" - "))
        .is_some_and(|(n, _)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

fn is_node_test_failure_line(line: &str) -> bool {
    let t = line.trim_start();
    if let Some(rest) = t.strip_prefix("✖ ").and_then(|s| s.strip_suffix("ms)")) {
        if let Some((_, dur)) = rest.rsplit_once('(') {
            if !dur.is_empty() && dur.bytes().all(|b| b.is_ascii_digit() || b == b'.') && dur.bytes().any(|b| b.is_ascii_digit()) {
                return true;
            }
        }
    }
    t.starts_with("not ok ")
}

fn green_node_test_spans(lines: &[&str], cmd: NodeTestCommand) -> Vec<std::ops::Range<usize>> {
    if cmd == NodeTestCommand::Other { return Vec::new(); }
    let mut spans = Vec::new();
    let (mut i, mut prev_summary_end) = (0usize, 0usize);
    while i < lines.len() {
        let pfx = if parse_node_summary_kv(lines[i], "ℹ ").is_some() {
            Some("ℹ ")
        } else if parse_node_summary_kv(lines[i], "# ").is_some() {
            Some("# ")
        } else {
            None
        };
        let Some(pfx) = pfx else { i += 1; continue };
        let block_start = i;
        let (mut tests, mut pass, mut fail, mut cancelled): (Option<usize>, Option<usize>, Option<usize>, Option<usize>) = (None, None, None, None);
        while i < lines.len() {
            let Some((k, v)) = parse_node_summary_kv(lines[i], pfx) else { break };
            match k {
                "tests" => tests = v.parse().ok(),
                "pass" => pass = v.parse().ok(),
                "fail" => fail = v.parse().ok(),
                "cancelled" => cancelled = v.parse().ok(),
                _ => {}
            }
            i += 1;
        }
        let block_end = i;
        if fail.is_some() {
            let green = tests.is_some_and(|n| n > 0)
                && pass.is_some_and(|p| p > 0)
                && fail == Some(0)
                && cancelled.unwrap_or(0) == 0;
            if green && !lines[prev_summary_end..block_start].iter().any(|l| is_node_test_failure_line(l)) {
                match cmd {
                    NodeTestCommand::Exclusive => spans.push(prev_summary_end..block_start),
                    NodeTestCommand::Wrapper => {
                        if let Some(rel) = lines[prev_summary_end..block_start].iter().position(|l| is_node_test_progress(l)) {
                            spans.push((prev_summary_end + rel + 1)..block_start);
                        }
                    }
                    NodeTestCommand::Other => {}
                }
            }
            prev_summary_end = block_end;
        }
    }
    spans
}

/// `exit 0, but the end of this log says: ...`, or None when the last LOG_END_BYTES of `read` hold no red. `read` is the
/// last bytes of the log, and the count of tests that ran is taken over all of it. `cut` says it starts inside the log, so
/// its first line may be the rest of a longer one and is not read.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn log_says(read: &[u8], cut: bool) -> Option<LogSays> {
    log_says_with_cmd(read, cut, NodeTestCommand::Wrapper)
}

pub(super) fn log_says_with_cmd(read: &[u8], cut: bool, node_test_cmd: NodeTestCommand) -> Option<LogSays> {
    /// Cargo's closing line under --no-fail-fast, `error: 2 targets failed:`: all a cut pipe may leave of a red.
    fn targets_failed(line: &str) -> bool {
        line.strip_prefix("error: ").and_then(|r| r.strip_suffix(" targets failed:").or_else(|| r.strip_suffix(" target failed:")))
            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
    }
    static COLOUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    // pytest; vitest and jest; playwright; node --test. Each is the runner's own summary line.
    static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:=+ )?([1-9]\d* failed)\b.* in \d|^ *Tests:? +([1-9]\d* failed)\b|^ +([1-9]\d* failed)$|^(?:ℹ|#) (fail [1-9]\d*)$").unwrap()
    });
    static NODE_FAIL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:ℹ|#) fail [1-9]\d*$").unwrap()
    });
    static CARGO_PASSED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^test result: \w+\. [1-9]\d* passed;").unwrap()
    });
    // Python unittest closing summary: `FAILED (failures=1)` / `FAILED (errors=2)`.
    static UNITTEST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(FAILED \((?:failures|errors)=[1-9]\d*[^)]*\))$").unwrap()
    });
    // Cargo refused a missing test target.
    static NO_TEST_TARGET: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^error: (no test target named `[^`]+`(?: in [^`]+|`[^`]+` package)?)").unwrap()
    });
    static COMPILE_ERR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^error: (could not compile `[^`]+`(?: \([^)]+\))?)").unwrap()
    });
    // Go test package failure line when `| tail` cut off `--- FAIL:`.
    static GO_PKG_FAIL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^FAIL\t[^\t]+\t").unwrap()
    });
    static VITEST_BANNER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^⎯+ +Startup Error +⎯+$").unwrap()
    });
    static VITEST_ERROR: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[A-Za-z]*Error\b").unwrap()
    });
    // The whole line, or a passing check's own words ("ok   an unknown id is refused rc 1") would count.
    // Narrowed to a contiguous trailing summary block at the log's end (allowing `rc 0` siblings,
    // blank lines, and `red on purpose:`): mid-log expected-failure probes followed by green output stay green.
    static RC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:rc [A-Za-z][\w.-]{0,39}[= ]|[A-Za-z][\w.-]{0,39} rc )[1-9]\d{0,2}$").unwrap()
    });
    static RC_ZERO: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:rc [A-Za-z][\w.-]{0,39}[= ]|[A-Za-z][\w.-]{0,39} rc )0$").unwrap()
    });
    let text = String::from_utf8_lossy(&read[read.len().saturating_sub(LOG_END_BYTES)..]);
    let text = COLOUR.replace_all(&text, "");
    let end_cut = cut || read.len() >= LOG_END_BYTES;
    let lines: Vec<&str> = text.lines().skip(usize::from(end_cut)).map(str::trim_end).collect();
    let green_node = green_node_test_spans(&lines, node_test_cmd);
    let in_green_node = |idx: usize| green_node.iter().any(|r| r.contains(&idx));
    let says_own_red = |line: &str| line.starts_with("test result: FAILED") || line.starts_with("error: test failed, to rerun pass") || targets_failed(line);
    let opens_run = |line: &str| {
        line.strip_prefix("running ")
            .and_then(|rest| rest.strip_suffix(" tests").or_else(|| rest.strip_suffix(" test")))
            .is_some_and(|digits| !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()))
            || line.trim_start().starts_with("Running ") && line.contains(" (")
            || line.trim_start().starts_with("Doc-tests ")
    };
    // A runner's own red is looked for over ALL of `read`, not only the last LOG_END_BYTES `lines`: a red that stands
    // above the window (a first crate's FAILED run) is still the job's red, and a later crate's `test result: ok`
    // inside the window must not answer it (the log read green and the job's real red is lost). When the log was cut
    // (it starts inside the log, not at a line) a red above the window is unseen, and the note counts (below). The
    // same bracket runs over all lines of `read`: a Go red (`--- FAIL:`, a package's FAIL, a summary line) outside a
    // passing run is the job's red too, not only a cargo one.
    let all_read = String::from_utf8_lossy(&read);
    let all_read_lines: Vec<&str> = all_read.lines().map(str::trim_end).collect();
    // A red word is output of a passing test only inside that test's own bracket: after the last run-opener line
    // above it, and before the first result line after that one. A red that stands below its own run's result line
    // belongs to no bracket (a suite whose verdict a pipe cut off between two green cargo runs) and counts. A bracket
    // also closes void at the next run-opener line: a run whose result line a pipe cut off borrows no later run's ok.
    // `in_passing_run` over one slice; the same bracket runs over all of `read` (all_read_lines) and the window.
    let in_passing_run = |slice: &[&str], idx: usize| slice[..idx].iter().rposition(|l| opens_run(l)).is_some_and(|at| {
        slice[at + 1..].iter().position(|l| l.starts_with("test result: ") || opens_run(l)).is_some_and(|off| at + 1 + off > idx && slice[at + 1 + off].starts_with("test result: ok"))
    });
    // A runner's own red: a cargo verdict, or a Go red (`--- FAIL:`, a package's FAIL, a runner's summary line) that
    // stands outside a passing run's bracket. A red inside a passing run is a passing test's own output, not the job's.
    // The cheap words are asked first: a line that matches no red word never pays for the bracket scan (a 679 KB log
    // of ok lines would otherwise make judging quadratic).
    let is_runner_red = |idx: usize, line: &str| says_own_red(line) || ((line.starts_with("--- FAIL: ") || GO_PKG_FAIL.is_match(line) || SUMMARY.is_match(line) || UNITTEST.is_match(line)) && !in_passing_run(&all_read_lines, idx));
    let own_red_anywhere = all_read_lines.iter().enumerate().any(|(i, l)| is_runner_red(i, l));
    // fab's own note counts when a runner's own red stands anywhere in the log (the note is its trace, and a red above
    // the window is still the job's red), or when it stands in no passing run's bracket and no ok result line above it
    // answers it. When the log was cut (truncated, first line partial) a red may stand above the window unseen, so the
    // note counts whatever the ok says. `cut` is the truncation flag, not the window's end_cut (always true here).
    let note_counts = |idx: usize| own_red_anywhere || (!in_passing_run(&lines, idx) && !(cut || lines[..idx].iter().rposition(|l| l.starts_with("test result: ")).is_some_and(|at| lines[at].starts_with("test result: ok"))));
    let (mut cargo, mut cargo_err, mut go, mut go_pkg) = (0usize, None::<&str>, 0usize, 0usize);
    let (mut no_target, mut compile_err, mut debug_id): (Option<String>, Option<String>, Option<String>) = (None, None, None);
    let (mut test_quoted, mut rc_quoted) = (Vec::<String>::new(), Vec::<String>::new());
    let (mut gate_done, mut gate_green, mut gate_red, mut red_on_purpose) = (false, false, false, false);
    for (idx, &line) in lines.iter().enumerate() {
        if let Some(part) = line.strip_prefix("land-gate: ") {
            gate_done |= part == "done";
            if let Some((_, rc)) = part.strip_prefix("part ").and_then(|p| p.split_once(" exit ")) {
                if rc == "0" { gate_green = true } else { gate_red = true }
            }
        } else if let Some(why) = line.strip_prefix(RED_ON_PURPOSE_PREFIX) {
            if !why.trim().is_empty() { red_on_purpose = true; }
        } else if line.starts_with("test result: FAILED") {
            if !in_green_node(idx) { cargo += 1; }
        } else if line.starts_with("error: test failed, to rerun pass") {
            if !in_green_node(idx) { cargo_err.get_or_insert("error: test failed"); }
        } else if targets_failed(line) {
            if !in_green_node(idx) { cargo_err = Some(line); }
        } else if let Some(c) = NO_TEST_TARGET.captures(line) {
            if !in_green_node(idx) && no_target.is_none() { no_target = Some(c[1].to_owned()); }
        } else if let Some(c) = COMPILE_ERR.captures(line) {
            if !in_green_node(idx) && compile_err.is_none() { compile_err = Some(c[1].to_owned()); }
        } else if line.starts_with("--- FAIL: ") {
            if !in_green_node(idx) && !in_passing_run(&lines, idx) { go += 1; }
        } else if GO_PKG_FAIL.is_match(line) {
            if !in_green_node(idx) && !in_passing_run(&lines, idx) { go_pkg += 1; }
        } else if let Some(id) = line.strip_prefix("[fab.test.failure_debug] ") {
            if debug_id.is_none() && !id.trim().is_empty() && note_counts(idx) { debug_id = Some(id.trim().to_owned()); }
        } else if let Some(said) = SUMMARY.captures(line).and_then(|c| c.iter().skip(1).flatten().next().map(|m| m.as_str()))
            .or_else(|| UNITTEST.captures(line).map(|c| c.get(1).unwrap().as_str()))
        {
            if in_green_node(idx) && !NODE_FAIL.is_match(line) { continue; }
            if !in_passing_run(&lines, idx) && !test_quoted.iter().any(|q| q == said) { test_quoted.push(said.to_owned()); }
        }
    }
    let vitest_startup = lines.iter().enumerate().any(|(i, &line)| {
        !in_green_node(i)
            && VITEST_BANNER.is_match(line)
            && lines[i + 1..]
                .iter()
                .copied()
                .find(|next| !next.is_empty())
                .is_some_and(|next| VITEST_ERROR.is_match(next))
    });
    if vitest_startup && !test_quoted.iter().any(|q| q == "Startup Error") {
        test_quoted.push("Startup Error".to_owned());
    }
    let mut trailing_rc: Vec<&str> = Vec::new();
    for &line in lines.iter().rev() {
        if line.is_empty() || line.starts_with(RED_ON_PURPOSE_PREFIX) || RC_ZERO.is_match(line) {
            continue;
        }
        if RC.is_match(line) {
            trailing_rc.push(line);
        } else {
            break;
        }
    }
    for line in trailing_rc.into_iter().rev() {
        if !rc_quoted.iter().any(|q| q == line) { rc_quoted.push(line.to_owned()); }
    }
    // A land gate gives its own verdict per part, and its tests print planted reds.
    if gate_done && gate_green && !gate_red { return None; }
    let has_runner_red = cargo > 0 || cargo_err.is_some() || no_target.is_some() || compile_err.is_some()
        || go > 0 || go_pkg > 0 || !test_quoted.is_empty();
    let has_any_red = has_runner_red || debug_id.is_some() || !rc_quoted.is_empty();
    let failed = has_any_red && !red_on_purpose;
    if !has_any_red && !lines.iter().any(|l| CARGO_PASSED.is_match(l)) && test_summary(read, cut).is_some_and(|s| s.ran == 0) {
        return Some(LogSays {
            reason: "no test ran (count 0): a filter that matched nothing runs nothing and ends 0, so this job proved nothing".into(),
            failed: false,
            zero_tests_fail: !red_on_purpose,
        });
    }
    let mut items: Vec<String> = Vec::new();
    if cargo > 0 { items.push(format!("test result: FAILED ({cargo})")); }
    else if let Some(said) = cargo_err { items.push(said.to_owned()); }
    if let Some(nt) = no_target { items.push(nt); }
    if let Some(ce) = compile_err { items.push(ce); }
    if go > 0 { items.push(format!("--- FAIL ({go})")); }
    else if go_pkg > 0 { items.push(format!("FAIL ({go_pkg})")); }
    items.extend(test_quoted);
    if !has_runner_red {
        if let Some(id) = debug_id { items.push(format!("failure_debug: {id}")); }
    }
    items.extend(rc_quoted);
    if items.is_empty() { return None; }
    let suffix = if failed { RED_ON_PURPOSE_HINT } else { "" };
    let budget = MAX_CHARS.saturating_sub(suffix.chars().count());
    let mut says = String::from("exit 0, but the end of this log says: ");
    let mut any = false;
    for (idx, item) in items.into_iter().enumerate() {
        let sep = if any { 2 } else { 0 };
        let avail = budget.saturating_sub(says.chars().count() + sep);
        if item.chars().count() > avail {
            if idx == 0 && avail > 3 {
                let cut_item: String = item.chars().take(avail - 3).collect();
                says.push_str(&cut_item);
                says.push_str("...");
                any = true;
            }
            break;
        }
        if any { says.push_str(", "); }
        says.push_str(&item);
        any = true;
    }
    if !any { return None; }
    says.push_str(suffix);
    Some(LogSays { reason: says, failed, zero_tests_fail: false })
}

/// The tests one program of a cargo test ran or skipped as ignored, and those its filter left out; None until its own
/// closing line.
type Program = (String, Option<(usize, usize)>);

/// `said`, or what `read` says of a `cargo test` of the job whose filter matched nothing: the job's other commands keep
/// its count above 0, so the count alone calls it green. `filters` is each call's own names (`reds_first::test_filters`).
/// A call ran nothing when no program of it ran a test and its filter left some out: a lib or a bin with none of the name
/// beside a suite that has it is how cargo runs every name. Each call's programs stand under its own `Finished` line;
/// where the log does not hold one such part for each call, which call ran what cannot be told and nothing changes.
pub(super) fn with_empty_filter(said: Option<LogSays>, read: &[u8], cut: bool, filters: &[Vec<String>]) -> Option<LogSays> {
    if counted_elsewhere(read) { return said; }
    static COLOUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    static BUILT: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\s*Finished .*target\(s\) in ").unwrap());
    static ENDED: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^test result: \w+\. ([0-9]+) passed; ([0-9]+) failed; ([0-9]+) ignored; ([0-9]+) measured; ([0-9]+) filtered out").unwrap()
    });
    if said.as_ref().is_some_and(|s| s.failed) || filters.iter().all(Vec::is_empty) { return said; }
    let text = String::from_utf8_lossy(read);
    let text = COLOUR.replace_all(&text, "");
    let mut calls: Vec<Vec<Program>> = Vec::new();
    let mut built = false;
    for line in text.lines().skip(usize::from(cut)).map(str::trim_end) {
        if BUILT.is_match(line) {
            calls.push(Vec::new());
            built = true;
        } else if let Some(name) = cargo_crate_name(line.trim_start()).filter(|_| built) {
            if let Some(call) = calls.last_mut() { call.push((name, None)); }
        } else if let Some(c) = ENDED.captures(line) {
            let n = |i: usize| c[i].parse::<usize>().unwrap_or(0);
            if let Some(last) = calls.last_mut().and_then(|call| call.last_mut()) { last.1 = Some((n(1) + n(2) + n(3) + n(4), n(5))); }
        }
    }
    // A build or a check ends on a Finished line too, and runs no test program.
    calls.retain(|call| !call.is_empty());
    if calls.len() != filters.len() {
        return said.or_else(|| (cut && calls.len() < filters.len()).then(|| LogSays {
            reason: "the log's start was not read: whether each cargo test's filter matched a test cannot be told".into(),
            failed: false,
            zero_tests_fail: false,
        }));
    }
    let (mut names, mut first, mut call_at) = (Vec::<&str>::new(), None, usize::MAX);
    for (i, (call, filter)) in calls.iter().zip(filters).enumerate() {
        let Some(counts) = call.iter().map(|(_, n)| *n).collect::<Option<Vec<_>>>() else { continue };
        let left_out: usize = counts.iter().map(|c| c.1).sum();
        if filter.is_empty() || left_out == 0 || counts.iter().any(|c| c.0 > 0) { continue; }
        names.extend(filter.iter().map(String::as_str));
        if first.is_none() { call_at = i; }
        first.get_or_insert((i + 1, left_out));
    }
    let Some((at, left_out)) = first else { return said };
    let mut named = names.join(", ");
    if named.chars().count() > 60 { named = format!("{}...", named.chars().take(57).collect::<String>()); }
    let mut crates: Vec<&str> = Vec::new();
    for (name, _) in &calls[call_at] {
        let name = name.as_str();
        if !name.is_empty() && !crates.contains(&name) { crates.push(name); }
    }
    let in_crate = if crates.is_empty() { String::new() } else { format!(" in {}", crates.join(", ")) };
    let opted_out = String::from_utf8_lossy(read).lines().any(|l| l.strip_prefix(RED_ON_PURPOSE_PREFIX).is_some_and(|why| !why.trim().is_empty()));
    Some(LogSays {
        reason: format!("no test ran{in_crate} for {named} (cargo test {at} of {}: 0 run, {left_out} filtered out): that filter proved nothing", filters.len()),
        failed: false,
        zero_tests_fail: !opted_out,
    })
}

/// Whether the log holds the line `fab test`'s own judge prints when a name ran 0 tests in one of its places but another place ran it: "fab test: NAME ran 0 tests in FILE, counted elsewhere" (byname.go's `group`).
fn counted_elsewhere(read: &[u8]) -> bool {
    String::from_utf8_lossy(read)
        .lines()
        .any(|l| l.starts_with("fab test: ") && l.ends_with(", counted elsewhere"))
}

/// The seconds a line's own ` in 12.17s` names, as milliseconds.
fn cargo_secs(line: &str) -> Option<u64> {
    let t = line.rsplit_once(" in ")?.1.trim();
    let (mins, secs) = match t.split_once('m') {
        Some((m, rest)) if !rest.is_empty() && rest.ends_with('s') => (m.trim().parse::<u64>().ok(), &rest[..rest.len() - 1]),
        _ if t.ends_with('s') => (None, &t[..t.len() - 1]),
        _ => return None,
    };
    let s: f64 = secs.trim().parse().ok()?;
    Some(((mins.unwrap_or(0) as f64 * 60.0 + s) * 1000.0).round() as u64)
}

/// What a cargo test's own log says of its two costs: the compile's `Finished... target(s) in Ns` and the tests' `test result:... finished in Ns`, each summed over the lines it holds — a job that runs cargo twice, or whose build script compiles before the test profile, says its whole compile, not only the last `Finished` it printed.
pub(super) fn cargo_phases(tail: &[u8]) -> Vec<StepUse> {
    let text = String::from_utf8_lossy(tail);
    let (mut compiled, mut tested, mut saw_test) = (None, 0u64, false);
    for line in text.lines() {
        let line = line.trim_start();
        if line.starts_with("Finished ") && line.contains("target(s) in ") {
            if let Some(ms) = cargo_secs(line) { compiled = Some(compiled.unwrap_or(0) + ms); }
        } else if line.starts_with("test result:") {
            if let Some(ms) = cargo_secs(line) { tested += ms; saw_test = true; }
        }
    }
    let phase = |kind: &str, wall_ms: u64| StepUse { kind: kind.to_owned(), steps: 1, wall_ms, held_ms: 0, used_ms: 0 };
    compiled.into_iter().map(|ms| phase("compile", ms)).chain(saw_test.then_some(phase("test", tested))).collect()
}

#[cfg(test)]
mod tests {
    use super::{cargo_phases, first_compiler_error, log_says, test_summary, tests_red, LOG_END_BYTES, MAX_CHARS};

    #[test]
    fn a_cargo_tests_log_says_how_long_it_compiled_and_how_long_it_tested() {
        let log = b"   Compiling fleetd-store v0.1.7 (/tmp/x)\n    Finished `test` profile [unoptimized] target(s) in 12.17s\nrunning 2 tests\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 393 filtered out; finished in 0.00s\n";
        let got = cargo_phases(log);
        assert_eq!(got.len(), 2, "{got:?}");
        assert_eq!((got[0].kind.as_str(), got[0].wall_ms), ("compile", 12_170), "{got:?}");
        assert_eq!((got[1].kind.as_str(), got[1].wall_ms), ("test", 0), "{got:?}");
        let mut far = b"    Finished `test` profile [unoptimized] target(s) in 3.5s\n".to_vec();
        far.extend(std::iter::repeat_n(b"x"[0], super::WIDE_END_BYTES / 2));
        far.extend_from_slice(b"test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 1.25s\n");
        let got = cargo_phases(&far);
        assert_eq!((got.first().map(|s| s.kind.as_str()), got.first().map(|s| s.wall_ms)), (Some("compile"), Some(3_500)), "{got:?}");
        let min_form = b"    Finished `test` profile [unoptimized] target(s) in 1m 01s\ntest result: ok. 2 failed; finished in 0.76s\n";
        let got = cargo_phases(min_form);
        assert_eq!((got.len(), got[0].kind.as_str(), got[0].wall_ms), (2, "compile", 61_000), "{got:?}");
        let twice = b"    Finished `test` profile [unoptimized] target(s) in 4m 15s\n    Finished `test` profile [unoptimized] target(s) in 48.30s\n    Finished `test` profile [unoptimized] target(s) in 0.10s\n";
        let got = cargo_phases(twice);
        assert_eq!((got.len(), got[0].wall_ms), (1, 303_400), "{got:?}");
    }

    #[test]
    fn a_log_without_the_lines_says_nothing() {
        assert!(cargo_phases(b"hello\nworld\n").is_empty());
        assert!(cargo_phases(b"").is_empty());
    }

    #[test]
    fn compile_error_fails_while_quoted_or_passing_gate_does_not() {
        let red = b"error[E0425]: cannot find value `x`\nerror: could not compile `fleetd-fab` (lib) due to 1 previous error\n";
        let got = log_says(red, false).expect("compile error must not pass silently");
        assert!(got.failed, "{got:?}");
        assert!(got.reason.contains("could not compile `fleetd-fab` (lib)"), "{got:?}");
        assert!(got.reason.contains("red on purpose: NAME"), "{got:?}");

        // job_53135aa8861c98114acbdbbc: --no-fail-fast and `| grep -v .. | tail` left cargo's closing line alone, exit 0, green.
        for (red, said) in [("error: 1 target failed:\n    `-p fleetd-store --lib`\n", "error: 1 target failed:"), ("error: 2 targets failed:\n", "error: 2 targets failed:")] {
            assert!(log_says(red.as_bytes(), false).is_some_and(|l| l.failed && l.reason.contains(said)), "{red}");
        }
        assert_eq!(log_says(b"  \"error: 1 target failed:\"\nerror: 1 target failed: said a test of ours\n", false), None);

        let quoted = b"running 1 test\n  \"error: could not compile `fake` (lib)\"\ntest prints_compile_err ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
        assert_eq!(log_says(quoted, false), None);

        let gate = b"error: could not compile `fixture` (lib)\nland-gate: part cargo-test exit 0\nland-gate: done\n";
        assert_eq!(log_says(gate, false), None);

        let compile = first_compiler_error(
            b"   Compiling mesh-node v0.1.0\n\x1b[1m\x1b[31merror[E0599]: no method named `read_view` found\x1b[0m\n    --> crates/mesh-node/src/simplex_host/native/runtime_tests/device_renewal.rs:1432:28\n     | ^^^^^^^^^^\nerror: could not compile `mesh-node` (lib test) due to 2 previous errors\n",
        );
        assert_eq!(compile.as_deref(), Some("error[E0599]: no method named `read_view` found (crates/mesh-node/src/simplex_host/native/runtime_tests/device_renewal.rs:1432:28)"), "{compile:?}");

        // A green run's end carries its counts and no error at all: nothing to name here.
        assert_eq!(first_compiler_error(b"running 2 tests\ntest result: ok. 2 passed; 0 failed; 0 ignored\n"), None);
        // Cargo's own closing line says nothing of the cause, and a quoted error inside a passing test is not one.
        assert_eq!(first_compiler_error(b"running 1 test\nerror: test failed, to rerun pass `--lib`\n"), None);
        // The words of a log are data: one line, cut at MAX_CHARS.
        let long = first_compiler_error(&format!("error[E0425]: {}\n", "x".repeat(400)).into_bytes()).expect("an error is always named");
        assert_eq!((long.chars().count(), long.contains('\n')), (MAX_CHARS, false), "{long:?}");
    }

    #[test]
    fn red_on_purpose_keeps_reason_and_drops_failed_while_unmarked_names_the_way() {
        let unmarked = b"test result: FAILED. 0 passed; 1 failed; 0 ignored\n";
        let fail = log_says(unmarked, false).expect("unmarked red must report");
        assert!(fail.failed, "{fail:?}");
        assert!(fail.reason.contains("red on purpose: NAME"), "{fail:?}");
        assert!(fail.reason.chars().count() <= 200, "{fail:?}");

        let marked = b"red on purpose: old-bug\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
        let ok = log_says(marked, false).expect("marked red must keep warning reason");
        assert!(!ok.failed, "{ok:?}");
        assert!(ok.reason.contains("test result: FAILED (1)"), "{ok:?}");

        // Blank name after "red on purpose:" does not opt out.
        let blank = b"red on purpose:   \ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n";
        assert!(log_says(blank, false).expect("blank opt-out must fail").failed);

        // Very long first item still leaves room for the opt-out hint and stays within MAX_CHARS.
        let long_name = "a".repeat(160);
        let long_log = format!("error: could not compile `{long_name}` (lib) due to 1 previous error\n");
        let long_fail = log_says(long_log.as_bytes(), false).expect("long compile error must fail");
        assert!(long_fail.failed, "{long_fail:?}");
        assert!(long_fail.reason.contains("red on purpose: NAME"), "{long_fail:?}");
        assert!(long_fail.reason.chars().count() <= 200, "{long_fail:?}");
    }

    #[test]
    fn a_note_of_a_passing_runs_own_words_is_answered_while_a_failed_runs_stays_red() {
        // The end of that job's log, cut to its last dozen lines: every test said ok, the run closed
        // `test result: ok. 8 passed`, and fab's note stands after it with the debugger's words under it.
        let job = concat!(
            "test tests::pa_nav_code_graph_reads_shebang_scripts_and_names_text_hits_on_a_miss ... ok\n",
            "\n",
            "test result: ok. 8 passed; 0 failed; 0 ignored; 0 measured; 2290 filtered out; finished in 0.70s\n",
            "\n",
            "test rules: 10310 tests of 102 crates keep them; 328 can skip and still say ok (--names lists them)\n",
            "[fab] building: 12 of 25 libraries came from the node's cache, 13 compiled (87 s one after another)\n",
            "\n",
            "[fab.test.failure_debug] tests::wanted\n",
            "pa debug: the test FAILED, no debugger values: its 60 s cap (--cap-s) ran out before the test stopped at a line: 1 s finding its program, 55 s building it anew with full debug information\n",
            "  `tests` of the name was not found at src/mcp-server/src/file_check_packages.rs:204: taken as the only function named `wanted`\n",
            "fabd-node: this job's own layer over shared folder 1 held 1093443584 bytes, in memory\n",
            "\n",
        );
        assert_eq!(log_says(job.as_bytes(), false), None, "{job}");

        // The same log with one test result FAILED is judged red: a runner's own verdict is never answered by a
        // sibling's ok, so the note beside it counts and says what decided the job.
        let failed = format!("{job}test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 1 filtered out\n");
        let got = log_says(failed.as_bytes(), false).expect("a FAILED run must not pass silently");
        assert!(got.failed && got.reason.contains("test result: FAILED (1)"), "{got:?}");

        // Keep: a note that stands in a run whose own result is FAILED still fails the job — a runner's own verdict is
        // never answered by a sibling's ok.
        let in_failed_run = "running 1 test\ntest a_test ... FAILED\n\nfailures:\n\n---- a_test stdout ----\n\nfailures:\n    a_test\n\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n[fab.test.failure_debug] a_test\n";
        let got = log_says(in_failed_run.as_bytes(), false).expect("a note in a FAILED run must not pass silently");
        assert!(got.failed && got.reason.contains("test result: FAILED (1)"), "{got:?}");

        // Keep: `red on purpose: NAME` still opts a red out while keeping the reason (the runner's own FAILED line is
        // what a log like this names; the note under it is answered by it).
        let marked = format!("red on purpose: a_test\n{in_failed_run}");
        let ok = log_says(marked.as_bytes(), false).expect("opted-out note keeps reason");
        assert!(!ok.failed && ok.reason.contains("test result: FAILED (1)"), "{ok:?}");

        // Keep: a red that stands between two runs is no run's own output — a `cargo test` of a green run above, a Go
        // suite whose verdict a pipe cut off, then another cargo run of a green run below. The ok below answers the
        // run it belongs to, not the red above it.
        let between_runs = concat!(
            "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-fab/aaaaaaaa11111111/out/fleetd_fab-aaaaaaaa11111111)\n",
            "running 1 test\ntest a ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
            "--- FAIL: TestA (0.01s)\nFAIL\texample.org/m\t0.02s\n===== 1 failed in 0.5s =====\n",
            "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/fleetd-chat/bbbbbbbb22222222/out/suite-bbbbbbbb22222222)\n",
            "running 1 test\ntest b ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        );
        let got = log_says(between_runs.as_bytes(), false).expect("a red between two runs must not pass silently");
        assert!(got.failed && got.reason.contains("--- FAIL (1)"), "{got:?}");

        // Keep: a log with no result line at all keeps today's reading — a pipe that cut the run's own verdict off
        // leaves the note to say what it can.
        let cut = "[fab.test.failure_debug] tests::wanted\n";
        let got = log_says(cut.as_bytes(), false).expect("a note with no verdict above it must not pass silently");
        assert!(got.failed && got.reason.contains("failure_debug: tests::wanted"), "{got:?}");

        let ok_filler = "     Running unittests src/lib.rs (/t/target/debug/deps/bbbbbbbb11112222)\nrunning 2 tests\ntest a ... ok\ntest b ... ok\ntest result: ok. 2 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n\n";
        let mut pad = String::new();
        while pad.len() < LOG_END_BYTES { pad.push_str(ok_filler); }
        let wide = format!("test result: FAILED. 0 passed; 1 failed; 0 ignored; 0 measured; 1 filtered out\n\n{pad}[fab.test.failure_debug] a_test\n");
        let got = log_says(wide.as_bytes(), false).expect("a red above the window must not pass silently");
        assert!(got.failed, "a red above the window stays red (wide log, {} bytes)", wide.len());

        let echo_then_go = "running go tests\n--- FAIL: TestA (0.01s)\nFAIL\texample.org/m\t0.02s\n";
        let got = log_says(echo_then_go.as_bytes(), false).expect("a Go red after an echo must not pass silently");
        assert!(got.failed && got.reason.contains("--- FAIL (1)"), "{got:?}");

        let cut_borrows = concat!(
            "running 1 test\ntest a ... ok\n",
            "--- FAIL: TestA (0.01s)\nFAIL\texample.org/m\t0.02s\n",
            "running 1 test\ntest b ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        );
        let got = log_says(cut_borrows.as_bytes(), false).expect("a cut run must not borrow a later ok");
        assert!(got.failed && got.reason.contains("--- FAIL (1)"), "{got:?}");

        let mut go_pad = String::new();
        while go_pad.len() < LOG_END_BYTES { go_pad.push_str(ok_filler); }
        let go_wide = format!("--- FAIL: TestA (0.01s)\nFAIL\texample.org/m\t0.02s\n\n{go_pad}[fab.test.failure_debug] example.org/m::TestA\n");
        let got = log_says(go_wide.as_bytes(), false).expect("a Go red above the window must not pass silently");
        assert!(got.failed, "a Go red above the window stays red (wide log, {} bytes)", go_wide.len());

        let singular_borrows = concat!(
            "running 2 tests\ntest x ... ok\n",
            "--- FAIL: TestA (0.01s)\nFAIL\texample.org/m\t0.02s\n",
            "running 1 test\ntest b ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s\n",
        );
        let got = log_says(singular_borrows.as_bytes(), false).expect("a singular run must not borrow a later ok");
        assert!(got.failed && got.reason.contains("--- FAIL (1)"), "{got:?}");
    }

    #[test]
    fn rows_that_are_red_in_a_job_that_ends_0_are_said() {
        let log = b"| test result: FAILED\nland-tests: 1 of 9796 failed: a/b/c::d\nfabd-node: warm target slot 4 swept\n";
        assert_eq!(tests_red(log).as_deref(), Some("tests: 1 of 9796 red: a/b/c::d"));
        assert_eq!(tests_red(b"land-tests: all 9796 passed\n"), None);
    }

    #[test]
    fn test_summary_names_crates_and_zero_test_runs() {
        let mut ws = String::new();
        for c in ["fleetd-actuators", "fleetd-bones", "fleetd-chat", "fleetd-planner"] {
            ws.push_str(&format!(
                "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/{c}/16d7b6ba35616ac6/out/suite-16d7b6ba35616ac6)\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 100 filtered out; finished in 0.00s\n\n"
            ));
        }
        ws.push_str(
            "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/fleetd-land/1ef1030a88cd133c/out/suite-1ef1030a88cd133c)\n\nrunning 1 test\ntest pace::the_pace_is_the_logs_and_a_silent_log_is_no_source ... ok\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 364 filtered out; finished in 0.01s\n",
        );
        let got = test_summary(ws.as_bytes(), false).expect("workspace run must summarize");
        assert_eq!((got.ran, got.failed, got.line.as_str()), (1, 0, "1 test in fleetd-land; 0 in 4 crates"));

        // Single crate with lib + suite + doc-tests collapses into one crate (never "0 in 2 crates").
        let merged = concat!(
            "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-fab/aaaaaaaa11111111/out/fleetd_fab-aaaaaaaa11111111)\n",
            "test result: ok. 3 passed; 0 failed; 0 ignored\n",
            "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/fleetd-fab/bbbbbbbb22222222/out/suite-bbbbbbbb22222222)\n",
            "test result: ok. 0 passed; 0 failed; 0 ignored\n",
            "   Doc-tests fleetd_fab\n",
            "test result: ok. 0 passed; 0 failed; 0 ignored\n",
        );
        let got = test_summary(merged.as_bytes(), false).expect("merged crate");
        assert_eq!((got.ran, got.line.as_str()), (3, "3 tests in fleetd-fab"));

        let part = format!(
            concat!(
                "    Finished `test` profile [unoptimized] target(s) in 1m 06s\n",
                "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-tasks/30a0cedb9f1b7079/out/fleetd_tasks-30a0cedb9f1b7079)\n",
                "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 542 filtered out; finished in 0.57s\n",
                "    Finished `test` profile [unoptimized] target(s) in 0.11s\n",
                "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-tasks/30a0cedb9f1b7079/out/fleetd_tasks-30a0cedb9f1b7079)\n",
                "running 12 tests\n",
                "test result: ok. 12 passed; 0 failed; 0 ignored; 0 measured; 531 filtered out; finished in 0.72s\n{}\n",
            ),
            crate::reds_first::AGAIN_LINE,
        );
        let got = test_summary(part.as_bytes(), false).expect("part summary");
        assert_eq!((got.ran, got.line.as_str()), (13, "13 of 543 tests in fleetd-tasks, those of what you changed; all: FAB_WHOLE=1"));
        // A whole ask again says only what ran: no log line begins with AGAIN_LINE.
        let whole = part.replace(crate::reds_first::AGAIN_LINE, "");
        assert_eq!(test_summary(whole.as_bytes(), false).expect("whole summary").line, "13 tests in fleetd-tasks");
        // A part runs one command per target (reds_first::Again::part), so it can hold a program other than the last one's:
        // `--lib` holds 543 and `--test suite` holds 783, and both are of the ask.
        let two = format!(
            concat!(
                "    Finished `test` profile [unoptimized] target(s) in 1m 06s\n",
                "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-tasks/30a0cedb9f1b7079/out/fleetd_tasks-30a0cedb9f1b7079)\n{}\n",
                "    Finished `test` profile [unoptimized] target(s) in 0.11s\n",
                "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/fleetd-tasks/30a0cedb9f1b7079/out/suite-30a0cedb9f1b7079)\n{}\n{}\n",
            ),
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 542 filtered out; finished in 0.57s",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 782 filtered out; finished in 0.72s",
            crate::reds_first::AGAIN_LINE,
        );
        assert_eq!(test_summary(two.as_bytes(), false).expect("two programs").line, "2 of 1326 tests in fleetd-tasks, those of what you changed; all: FAB_WHOLE=1");
        let child = "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 339 filtered out; finished in 0.00s\n";
        let under = format!(
            concat!(
                "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-infra/665f98adaee62710/out/fleetd_infra-665f98adaee62710)\n{}\n{}\n{}\n",
            ),
            child,
            child,
            "test result: ok. 331 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 33.82s",
        );
        let under = format!("{under}{}\n", crate::reds_first::AGAIN_LINE);
        assert_eq!(test_summary(under.as_bytes(), false).expect("child under a program").line, "331 tests in fleetd-infra, those of what you changed; all: FAB_WHOLE=1");

        // 0 tests in a single named crate vs across multiple crates.
        let zero_one = "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/fleetd-planner/bff653d0ed2ff95b/out/suite-bff653d0ed2ff95b)\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 783 filtered out; finished in 0.00s\n";
        let got = test_summary(zero_one.as_bytes(), false).expect("zero single crate");
        assert_eq!((got.ran, got.line.as_str()), (0, "0 tests in fleetd-planner"));
        assert!(log_says(zero_one.as_bytes(), false).is_some_and(|l| l.reason.starts_with("no test ran (count 0)")));
        let dir = std::env::temp_dir().join(format!("fab-log-says-18637-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("job_18637.log");
        let zero_part = format!("{zero_one}{}\n", crate::reds_first::NO_TEST_RAN);
        std::fs::write(&path, &zero_part).expect("write log");
        let out: Result<crate::engine::ExecutionOutput, ()> = Ok(crate::engine::ExecutionOutput {
            exit_code: 0, log_path: path.to_string_lossy().into_owned(), cancelled: false, overrun: false, reserved_cpus: Vec::new(), cpu_s: None,
        });
        let end = super::EndLog::inspect(&out, &[vec!["suite".to_owned()]], super::NodeTestCommand::Wrapper);
        assert_eq!(end.tests_ran, Some(0), "{:?}", end.tests_ran);
        assert!(end.reason.as_deref().is_some_and(|r| r.starts_with("no test ran (count 0)")), "reason={:?}", end.reason);
        assert!(end.zero_tests_fail, "a part that ran no test is not green");
        std::fs::remove_dir_all(&dir).ok();

        // Failed tests include "(N failed)".
        let red = "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/fleetd-chat/1111111122222222/out/suite-1111111122222222)\ntest result: FAILED. 2 passed; 1 failed; 0 ignored\n";
        let got = test_summary(red.as_bytes(), false).expect("red summary");
        assert_eq!((got.ran, got.failed, got.line.as_str()), (3, 1, "3 tests in fleetd-chat (1 failed)"));

        let unrun = "     Running unittests src/lib.rs (/tmp/t/build/fleetd-seats/0123456789abcdef/out/fleetd_seats-0123456789abcdef)\n\nland-skip: duty::start::confined needs a kernel that gives user namespaces\ntest duty::start::confined ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
        let got = test_summary(unrun.as_bytes(), false).expect("a run with a test not run here");
        assert_eq!((got.ran, got.line.as_str()), (1, "1 test in fleetd-seats, 1 did not run here: duty::start::confined (needs a kernel that gives user namespaces)"));

        // Go verbose + empty package.
        let go_log = "--- PASS: TestOne (0.00s)\nok  \tpkg/a\t0.01s\nok  \tpkg/b\t0.01s [no tests to run]\n";
        let got = test_summary(go_log.as_bytes(), false).expect("go summary");
        assert_eq!((got.ran, got.line.as_str()), (1, "1 test in pkg/a; 0 in 1 package"));

        // Non-verbose Go ok beside a sibling [no tests to run] is not falsely 0 tests.
        let go_nonverbose = "ok  \tpkg/a\t0.05s\nok  \tpkg/b\t0.01s [no tests to run]\n";
        assert_eq!(test_summary(go_nonverbose.as_bytes(), false), None);
        assert_eq!(log_says(go_nonverbose.as_bytes(), false), None);

        let cut_log = "the rest of a line\ntest result: ok. 5 passed; 0 failed; 0 ignored\n   Doc-tests fleetd_store\ntest result: ok. 0 passed; 0 failed; 0 ignored\n";
        let got = test_summary(cut_log.as_bytes(), true).expect("cut summary");
        assert_eq!((got.ran, got.line.as_str()), (5, "at least 5 tests, the log's start was not read"));

        // The count is taken past the 64 KiB end the reds are read from: tests that ran before it keep the job from "0 ran".
        let mut long = b"test result: ok. 5 passed; 0 failed; 0 ignored\n".to_vec();
        long.extend(b"x\n".repeat(super::LOG_END_BYTES));
        long.extend_from_slice(b"   Doc-tests fleetd_store\ntest result: ok. 0 passed; 0 failed; 0 ignored\n");
        assert_eq!(log_says(&long, false), None);

        let child = "running 1 test\n\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 339 filtered out; finished in 0.00s\n";
        let with_children = format!(
            "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-infra/665f98adaee62710/out/fleetd_infra-665f98adaee62710)\n\nrunning 340 tests\n{child}{child}test result: ok. 331 passed; 0 failed; 9 ignored; 0 measured; 0 filtered out; finished in 33.82s\n\n     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-store/7e54e772b3c57be8/out/fleetd_store-7e54e772b3c57be8)\n\nrunning 161 tests\ntest result: ok. 161 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 5.78s\n"
        );
        let got = test_summary(with_children.as_bytes(), false).expect("children under a program");
        assert_eq!((got.ran, got.line.as_str()), (492, "331 tests in fleetd-infra, 161 in fleetd-store"));
        let cut_children = format!("the rest of a line\n{child}test result: ok. 331 passed; 0 failed; 9 ignored\n");
        let got = test_summary(cut_children.as_bytes(), true).expect("cut with a child");
        assert_eq!((got.ran, got.line.as_str()), (331, "at least 331 tests, the log's start was not read"));

        // A failure's text quotes result lines, in its failures block and after the program's own closing line (the
        // debugger's locals of job_bce58a654b78841d2fa70642): only the program's own lines count.
        let quoting = concat!(
            "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-fab/43ffa68bfa5692fd/out/fleetd_fab-43ffa68bfa5692fd)\n",
            "running 7 tests\ntest result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 6 filtered out\n",
            "failures:\n\n---- a_test stdout ----\n  log = \"test result: ok. 9 passed; 0 failed\"\n\nfailures:\n    a_test\n\n",
            "test result: FAILED. 6 passed; 1 failed; 0 ignored; 0 measured; 383 filtered out\n",
            "[fab.test.failure_debug] a_test\n",
            "  from 667: let with_children = format!( \"test result: ok. 331 passed; 0 failed; 9 ignored\"\n",
        );
        let got = test_summary(quoting.as_bytes(), false).expect("a failure that quotes result lines");
        assert_eq!((got.ran, got.failed, got.line.as_str()), (7, 1, "7 tests in fleetd-fab (1 failed)"));

        // Non-test log produces no summary.
        assert_eq!(test_summary(b"hello world\n", false), None);

        let built = "    Finished `test` profile [unoptimized] target(s) in 1.00s\n";
        let program = |target: &str, ran: usize, ignored: usize, out: usize| {
            format!("     Running unittests src/lib.rs (/tmp/t/build/{target}/0123456789abcdef/out/{target}-0123456789abcdef)\ntest result: ok. {ran} passed; 0 failed; {ignored} ignored; 0 measured; {out} filtered out; finished in 0.00s\n")
        };
        let cargo = |programs: &[String]| format!("{built}{}", programs.concat());
        let empty = cargo(&[program("a", 0, 0, 7), program("a-suite", 0, 0, 865)]);
        // One suite of three has the name: that is how cargo runs every name.
        let found = cargo(&[program("b", 0, 0, 3), program("b-suite", 1, 0, 9)]);
        let asked = |names: &[&str]| crate::reds_first::test_filters(&["sh", "-c", &names.iter().map(|n| format!("cargo test -p a {n} 2>&1")).collect::<Vec<_>>().join(" && ")].map(str::to_owned));
        let said = |log: &str, cut: bool, names: &[&str]| super::with_empty_filter(None, log.as_bytes(), cut, &asked(names));
        let got = said(&format!("{empty}{found}"), false, &["gone::", "here"]).expect("the empty call is named");
        assert_eq!(got.reason, "no test ran in a, a-suite for gone:: (cargo test 1 of 2: 0 run, 872 filtered out): that filter proved nothing");
        assert!(got.zero_tests_fail);
        for (log, names) in [
            (found.clone(), &["here"][..]),
            // No name asked (`--skip` leaves tests out too), an ignored test of the name, a count that does not say which call.
            (format!("{empty}{found}"), &["-- --skip x", "here"][..]),
            (cargo(&[program("a", 0, 1, 7)]), &["slow_one"][..]),
            (empty.clone(), &["gone", "here"][..]),
        ] {
            assert_eq!(said(&log, false, names), None, "{names:?}\n{log}");
        }
        let cut = said(&format!("cut line\n{found}"), true, &["gone", "here"]).expect("a cut log says so");
        assert!(cut.reason.contains("cannot be told") && !cut.zero_tests_fail, "{cut:?}");

        let marker = "fab test: lanecap_sample:: ran 0 tests in rust/crates/fleetd-bones/src/lanecap_sample.rs, counted elsewhere\n";
        let with_marker = format!("{empty}{found}{marker}");
        assert_eq!(said(&with_marker, false, &["gone::", "here"]), None, "byname's line leaves the 0 to byname");
        // The green run beside it keeps its count; only the empty call's 0 is answered.
        let green = cargo(&[program("b", 0, 0, 3), program("b-suite", 21, 0, 9)]);
        assert_eq!(said(&format!("{empty}{green}{marker}"), false, &["gone::", "here"]), None);
    }

    #[test]
    fn rc_lines_and_zero_tests_respect_opt_out_and_missing_tool_log() {
        let rc = log_says(b"REPORT rc 1\n", false).expect("rc 1 must report");
        assert!(rc.failed && rc.reason.contains("REPORT rc 1") && rc.reason.contains("red on purpose: NAME"), "{rc:?}");
        let rc_ok = log_says(b"REPORT rc 1\nred on purpose: expected\n", false).expect("opted-out rc keeps reason");
        assert!(!rc_ok.failed && rc_ok.reason.contains("REPORT rc 1"), "{rc_ok:?}");

        // Mid-log expected failure followed by passing output must not turn a green job red.
        assert_eq!(log_says(b"probe rc 1\nverified expected refusal\ntest result: ok. 5 passed; 0 failed; 0 ignored\n", false), None);
        assert_eq!(log_says(b"bad_input rc 1\nall checks passed\n", false), None);
        // A non-zero rc line inside a contiguous trailing summary block at the log's end still fails,
        // even when followed by a zero rc sibling or trailing blank lines.
        let end_block = log_says(b"running checks\nstep1 rc 1\nstep2 rc 0\n\n", false).expect("trailing rc summary must report");
        assert!(end_block.failed && end_block.reason.contains("step1 rc 1") && !end_block.reason.contains("step2 rc 0"), "{end_block:?}");

        let zero = log_says(b"running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored\n", false).expect("count 0 must report");
        assert!(!zero.failed && zero.zero_tests_fail, "{zero:?}");
        let zero_ok = log_says(b"running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored\nred on purpose: empty-filter\n", false).expect("opted-out count 0 keeps reason");
        assert!(!zero_ok.failed && !zero_ok.zero_tests_fail, "{zero_ok:?}");

        let other_runner = b"test result: ok. 0 passed; 0 failed; 0 ignored\nRan 7 tests in 8.943s\n\nOK\n";
        assert_eq!(log_says(other_runner, false), None);
        assert_eq!(test_summary(other_runner, false), Some(super::TestSummary { ran: 7, failed: 0, line: "7 tests".into() }));
        let pytest_runner = b"test result: ok. 0 passed; 0 failed; 0 ignored\n===== 7 passed in 1.23s =====\n";
        assert_eq!(log_says(pytest_runner, false), None);
        assert_eq!(test_summary(pytest_runner, false), None);

        assert!(super::missing_tool_in_log(b"bash: line 1: rustc: command not found\n"));
        assert!(super::missing_tool_in_log(b"sh: 1: cargo: not found\n"));
        assert!(super::missing_tool_in_log(b"bash: ./bin: Permission denied\n"));
        assert!(!super::missing_tool_in_log(b"custom assertion failed with status 127\n"));

        let denied = b"bash: line 1: ./box.sh: Permission denied\n";
        assert_eq!(super::not_executable_in_tree(denied).as_deref(), Some("./box.sh"), "{denied:?}");
        assert_eq!(super::not_executable_in_tree(b"sh: scripts/run.sh: Permission denied\n").as_deref(), Some("scripts/run.sh"));
        assert_eq!(super::not_executable_in_tree(b"bash: /usr/bin/box.sh: Permission denied\n"), None);
        assert_eq!(super::not_executable_in_tree(b"bash: ./box.sh: No such file or directory\n"), None);
        assert_eq!(super::not_executable_in_tree(b"bash: box.sh: command not found\n"), None);
        // The last word decided the run: an earlier denial of a file of the tree says nothing when a later line names
        // a missing tool. The job still lacks it, so it still moves (a look at this change found the first form).
        assert_eq!(super::not_executable_in_tree(b"bash: ./opt.sh: Permission denied\ncargo: command not found\n"), None);
        assert_eq!(super::not_executable_in_tree(b"bash: ./opt.sh: Permission denied\n").as_deref(), Some("./opt.sh"));
        // A later denial whose path is no file of the tree clears it too: that end may run on another box, so the job moves.
        assert_eq!(super::not_executable_in_tree(b"bash: line 1: ./helper.sh: Permission denied\nbash: line 2: /opt/tool: Permission denied\n"), None);
        // The same read the run makes: `inspect` reads the log off disk, so the end it answers is the end the engine sees.
        let dir = std::env::temp_dir().join(format!("fab-log-says-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("a place to write a log");
        let ran = |name: &str, code: i32, log: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, log).expect("the log stands where the run left it");
            let out: Result<crate::engine::ExecutionOutput, ()> = Ok(crate::engine::ExecutionOutput { exit_code: code, log_path: path.to_string_lossy().into_owned(), cancelled: false, overrun: false, reserved_cpus: Vec::new(), cpu_s: None });
            super::EndLog::inspect(&out, &[], super::NodeTestCommand::Wrapper)
        };
        let moved = ran("moved.log", 126, b"bash: line 1: foo: command not found\n");
        assert!(moved.lacks_tool && moved.lacks_tool_move && moved.not_executable.is_none() && moved.reason.is_none(), "a tool the box lacks moves: lack={} move={} own={:?}", moved.lacks_tool, moved.lacks_tool_move, moved.not_executable);
        let own = ran("own.log", 126, denied);
        assert!(own.lacks_tool && !own.lacks_tool_move, "a file of the tree is its own red: lack={} move={}", own.lacks_tool, own.lacks_tool_move);
        assert!(own.not_executable.is_some(), "the file is named: {:?}", own.not_executable);
        assert_eq!(own.reason.as_deref(), Some("./box.sh is not executable: chmod +x and commit it, or run it with bash ./box.sh"), "the reason says what to do with the file: {:?}", own.reason);
        std::fs::remove_dir_all(&dir).ok();
        // >12 failing Cargo tests (ignoring nested stdout failure) and Go tests (collapsing TestSuites container to leaf subtests).
        let mut clog = String::from("     Running tests/suite.rs (/tmp/t/build/fleetd-fab/0123456789abcdef/out/suite-0123456789abcdef)\nrunning 20 tests\n");
        for i in 1..=15 { clog.push_str(&format!("test m::t{i:02} ... FAILED\n")); }
        clog.push_str("\nfailures:\n\n---- m::t01 stdout ----\ntest fake_inner ... FAILED\n\nfailures:\n    fake_inner\n\ntest result: FAILED. 0 passed; 1 failed\nerror: test failed, to rerun pass `-p inner --lib`\n\nfailures:\n");
        for i in 1..=15 { clog.push_str(&format!("    m::t{i:02}\n")); }
        clog.push_str("\ntest result: FAILED. 5 passed; 15 failed; 0 ignored\n\nerror: test failed, to rerun pass `-p fleetd-fab --test suite`\n");
        let got = super::extract_red_tests(clog.as_bytes(), false);
        assert_eq!(got.len(), 15);
        assert_eq!(got[0], super::RedTest::Cargo { crate_name: Some("fleetd-fab".into()), target: Some("--test suite".into()), suite: Some("suite".into()), test: "m::t01".into() });
        assert!(!got.iter().any(|r| matches!(r, super::RedTest::Cargo { test, .. } if test == "fake_inner")));
        let glog = "--- FAIL: TestA (0.01s)\nFAIL\nFAIL\tfleet/checks\t0.02s\n--- FAIL: TestSuites (1.2s)\n    --- FAIL: TestSuites/scripts/a (0.4s)\n    --- FAIL: TestSuites/scripts/b (0.5s)\nFAIL\nFAIL\tfleet/go/suites\t1.2s\n";
        assert_eq!(super::extract_red_tests(glog.as_bytes(), false), vec![
            super::RedTest::Go { package: "fleet/checks".into(), test: "TestA".into() },
            super::RedTest::Go { package: "fleet/go/suites".into(), test: "TestSuites/scripts/a".into() },
            super::RedTest::Go { package: "fleet/go/suites".into(), test: "TestSuites/scripts/b".into() },
        ]);
        // job_03d99642d36173e21c488e73: unittest named its red only here, and the record had no `red_tests`. A print that
        // only looks like one, without the rule above it, names nothing; a subtest or a second report names no second test.
        let rule = "=".repeat(70);
        let ulog = format!("test_whole_source_and_published_pair (__main__.MaintainedIntegration.test_whole_source_and_published_pair) ... FAIL\nERROR: not a report (of.anything)\nFAIL\n\n{rule}\nFAIL: test_whole_source_and_published_pair (__main__.MaintainedIntegration.test_whole_source_and_published_pair)\n{}\nTraceback (most recent call last):\n{rule}\nFAIL: test_whole_source_and_published_pair (__main__.MaintainedIntegration.test_whole_source_and_published_pair) (i=1)\n{rule}\nERROR: setUpClass (__main__.Older)\n{rule}\nERROR: test_old (pkg.test_mod.Before311)\nRan 13 tests in 12.150s\n\nFAILED (failures=1)\n", "-".repeat(70));
        let py = |suite: &str, test: &str| serde_json::json!({"runner": "python", "suite": suite, "test": test});
        assert_eq!(serde_json::to_value(super::extract_red_tests(ulog.as_bytes(), false)).unwrap(), serde_json::json!([
            py("__main__.MaintainedIntegration", "test_whole_source_and_published_pair"), py("__main__.Older", "setUpClass"), py("pkg.test_mod.Before311", "test_old"),
        ]));
        let plog = "FAILED before/the::summary\n=========================== short test summary info ============================\nFAILED tests/test_a.py::TestA::test_b - assert 1 == 2\nERROR tests/test_a.py::test_c[x y] - KeyError\nFAILED tests/test_a.py::TestA::test_b\n========================= 2 failed, 1 error in 0.12s ==========================\nFAILED after/the::summary\n";
        assert_eq!(serde_json::to_value(super::extract_red_tests(plog.as_bytes(), false)).unwrap(), serde_json::json!([
            py("tests/test_a.py", "TestA::test_b"), py("tests/test_a.py", "test_c[x y]"),
        ]));
        // Clippy warning extraction: denied clippy lint captured; error[E....] suppresses warnings to empty vec.
        let warn_msg = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"clippy::unnecessary_to_owned"},"spans":[{"file_name":"crates/fleetd-fab/src/server.rs","line_start":42,"is_primary":true}]}}"#;
        let err_msg = r#"{"reason":"compiler-message","message":{"level":"error","code":{"code":"E0716"},"spans":[{"file_name":"crates/fleetd-fab/src/server.rs","line_start":43,"is_primary":true}]}}"#;
        assert_eq!(super::extract_clippy_warnings(warn_msg.as_bytes(), false), Some(vec![super::ClippyWarning { file: "crates/fleetd-fab/src/server.rs".into(), line: 42, code: "clippy::unnecessary_to_owned".into() }]));
        assert_eq!(super::extract_clippy_warnings(format!("{warn_msg}\n{err_msg}").as_bytes(), false), Some(vec![]));
    }

    #[test]
    fn a_vitest_startup_banner_with_its_error_is_red_but_quoted_words_are_not() {
        // The job's real tail, colour codes included: 7 `⎯` left, 8 right (vitest pads to 30 columns).
        let banner = format!("\u{1b}[31m{}\u{1b}[39m\u{1b}[1m\u{1b}[41m Startup Error \u{1b}[49m\u{1b}[22m\u{1b}[31m{}\u{1b}[39m", "⎯".repeat(7), "⎯".repeat(8));
        let real = format!("{banner}\nError: Failed to load custom Reporter from basic\n  [cause]: Error: Failed to load url basic (resolved id: basic). Does the file exist?\n");
        let got = log_says(real.as_bytes(), false).expect("a vitest startup error must not pass silently");
        assert!(got.failed && got.reason.contains("Startup Error") && got.reason.contains("red on purpose: NAME"), "{got:?}");

        // A grep's `file:line:` prefix, a banner with no Error line after it, and a test's own name all stay green.
        assert_eq!(log_says(format!("out.log:41:{banner}\nout.log:42:Error: Failed to load custom Reporter from basic\n").as_bytes(), false), None);
        assert_eq!(log_says(format!("{banner}\n2 passed\n").as_bytes(), false), None);
        assert_eq!(log_says(b"test startup_error_banner ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored\n", false), None);

        // "red on purpose: NAME" still opts the real banner out while keeping the reason.
        let opted = log_says(format!("{real}\nred on purpose: reporter-probe\n").as_bytes(), false).expect("opted-out startup error keeps reason");
        assert!(!opted.failed && opted.reason.contains("Startup Error"), "{opted:?}");
    }

    #[test]
    fn unittest_summary_reads_outer_count_and_ignores_quoted_or_nested_counts() {
        let dir = std::env::temp_dir().join(format!("fab-log-says-17487-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let inspect = |name: &str, code: i32, log: &[u8]| {
            let path = dir.join(name);
            std::fs::write(&path, log).expect("write log");
            let out: Result<crate::engine::ExecutionOutput, ()> = Ok(crate::engine::ExecutionOutput {
                exit_code: code, log_path: path.to_string_lossy().into_owned(), cancelled: false, overrun: false, reserved_cpus: Vec::new(), cpu_s: None,
            });
            super::EndLog::inspect(&out, &[], super::NodeTestCommand::Wrapper)
        };

        // Exact witness shape of job_778acd850cd9266e5886d426 (ResourceWarning quotes fake cargo lines; unittest closes 149 / skipped=1 / exit 0).
        let witness = concat!(
            "/wt/test_port_screen.py:962: ResourceWarning: unclosed file\n",
            "  open(bin_ + \"/cargo\", \"w\").write('#!/bin/sh\\necho \"test result: ok. 2 passed; 0 failed\"\\nexit 0\\n')\n",
            "/wt/test_port_screen.py:969: ResourceWarning: unclosed file\n",
            "  open(bin_ + \"/cargo\", \"w\").write('#!/bin/sh\\necho \"test result: FAILED. 0 passed; 1 failed\"\\nexit 101\\n')\n",
            ".\n----------------------------------------------------------------------\nRan 149 tests in 73.206s\n\nOK (skipped=1)\n",
        );
        let got = test_summary(witness.as_bytes(), false).expect("unittest summary");
        assert_eq!((got.ran, got.failed, got.line.as_str()), (149, 0, "149 tests, 1 skipped"));
        let end = inspect("witness.log", 0, witness.as_bytes());
        assert!(!end.failed && end.tests_ran == Some(149));
        assert_eq!(super::summary_for_exit(end.test_summary, 0, end.zero_tests_fail).as_deref(), Some("149 tests, 1 skipped"));

        // Nested column-0 fake cargo + inner unittest before outer unittest, plus FAILED/skipped/NO TESTS RAN, plus cargo child-fail and cargo-over-unittest.
        for (log, want) in [
            ("test result: ok. 2 passed; 0 failed\ntest result: FAILED. 0 passed; 1 failed\nRan 3 tests in 0.001s\n\nFAILED (failures=1)\n.\nRan 149 tests in 73.206s\n\nOK (skipped=1)\n", (149, 0, "149 tests, 1 skipped")),
            ("Ran 10 tests in 0.250s\n\nFAILED (failures=1, errors=2)\n", (10, 3, "10 tests (3 failed)")),
            ("Ran 10 tests in 0.250s\n\nFAILED (failures=1, errors=1, skipped=2)\n", (10, 2, "10 tests, 2 failed, 2 skipped")),
            ("Ran 0 tests in 0.000s\n\nNO TESTS RAN\n", (0, 0, "0 tests")),
            ("     Running tests/suite.rs (/tmp/t/build/fleetd-fab/0123456789abcdef/out/suite-0123456789abcdef)\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\ntest result: ok. 10 passed; 0 failed; 0 ignored\n", (10, 0, "10 tests in fleetd-fab")),
            ("     Running tests/suite.rs (/tmp/t/build/fleetd-fab/0123456789abcdef/out/suite-0123456789abcdef)\nRan 3 tests in 0.001s\n\nOK\ntest result: ok. 5 passed; 0 failed; 0 ignored\n", (5, 0, "5 tests in fleetd-fab")),
        ] {
            let got = test_summary(log.as_bytes(), false).expect("summary");
            assert_eq!((got.ran, got.failed, got.line.as_str()), want, "{log}");
        }

        let two_suites = concat!(
            "Ran 302 tests in 39.824s\n\nOK\n",
            "Ran 66 tests in 5.159s\n\nOK\n",
        );
        let got = test_summary(two_suites.as_bytes(), false).expect("two unittest suites");
        assert_eq!((got.ran, got.failed, got.line.as_str()), (368, 0, "368 tests in 2 suites"));
        // A failure in any one suite stays a failure (sum of failures, not the last suite's).
        let one_red = "Ran 302 tests in 39.824s\n\nFAILED (failures=1)\nRan 66 tests in 5.159s\n\nOK\n";
        let got = test_summary(one_red.as_bytes(), false).expect("one red suite");
        assert_eq!((got.ran, got.failed, got.line.as_str()), (368, 1, "368 tests in 2 suites (1 failed)"));
        let one_suite = "Ran 302 tests in 39.824s\n\nOK\n";
        let got = test_summary(one_suite.as_bytes(), false).expect("one suite");
        assert_eq!((got.ran, got.failed, got.line.as_str()), (302, 0, "302 tests"));
        let cut_suites = "the rest of a line\nRan 302 tests in 39.824s\n\nOK\nRan 66 tests in 5.159s\n\nOK\n";
        let got = test_summary(cut_suites.as_bytes(), true).expect("cut two suites");
        assert_eq!((got.ran, got.line.as_str()), (368, "at least 368 tests in 2 suites, the log's start was not read"));

        let piped = concat!(
            "     Running unittests src/lib.rs (/tmp/fab-sccache/target/debug/build/fleetd-infra/8cd9103caea1bdaf/out/fleetd_infra-8cd9103caea1bdaf)\n",
            "running 1 test\ntest gitstore::tests::a_store_at_or_under_the_pack_bound_is_left_alone ... ok\n",
            "test result: ok. 1 passed; 0 failed; 0 ignored; 0 measured; 307 filtered out; finished in 0.00s\n",
            "test result: ok. 4 passed; 0 failed; 0 ignored; 0 measured; 479 filtered out; finished in 0.16s\n",
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.00s\n",
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 923 filtered out; finished in 0.00s\n",
            "test result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 683 filtered out; finished in 0.00s\n",
        );
        assert_eq!(log_says(piped.as_bytes(), false), None, "{piped}");
        assert_eq!(test_summary(piped.as_bytes(), false).map(|s| s.ran), Some(0));
        // A log with no test at all keeps its "no test ran".
        assert!(log_says(b"running 0 tests\ntest result: ok. 0 passed; 0 failed; 0 ignored\n", false)
            .is_some_and(|l| l.reason.starts_with("no test ran (count 0)")));

        let fixture = "❯ source-census census-b.test.mjs (1 test | 1 failed) 8ms\nTest Files  1 failed | 3 passed (4)\n     Tests  1 failed | 3 passed (4)\n";
        let node_red_then_green = format!("{fixture}✔ a test of ours (12ms)\nℹ tests 29\nℹ pass 29\nℹ fail 0\n");
        assert!(log_says(node_red_then_green.as_bytes(), false).is_some_and(|l| l.failed), "{node_red_then_green}");
        // Keep: a cargo FAILED under --no-fail-fast is answered by no sibling's green `test result: ok. 0 passed`.
        let cargo_no_fail_fast = "test result: ok. 0 passed; 0 failed; 0 ignored\n     Running tests/suite.rs (/tmp/t/out/suite-0123456789abcdef)\ntest result: FAILED. 0 passed; 1 failed; 0 ignored\n";
        assert!(log_says(cargo_no_fail_fast.as_bytes(), false).is_some_and(|l| l.failed), "{cargo_no_fail_fast}");
        // Keep: every red closing shape stays red, whatever green closing follows it.
        for (log, said) in [
            ("ℹ fail 1\n✔ a test of ours (12ms)\nℹ pass 28\nℹ fail 0\n", "fail 1"),
            ("FAILED (failures=1)\nRan 10 tests in 0.250s\n\nℹ fail 0\n", "FAILED (failures=1)"),
            ("=== 1 failed, 2 passed in 0.50s ===\nℹ fail 0\n", "1 failed"),
        ] {
            assert!(log_says(log.as_bytes(), false).is_some_and(|l| l.failed && l.reason.contains(said)), "{log}");
        }

        // Exit-code reconciliation: contradictions say so in words and go by exit; agreements stay plain.
        for (name, code, log, want) in [
            ("fail-0.log", 0, "red on purpose: demo\ntest result: FAILED. 2 passed; 1 failed; 0 ignored\n", "log count contradicts exit 0 (parsed: 3 tests (1 failed)); going by exit 0"),
            ("ok-1.log", 1, "Ran 149 tests in 73.206s\n\nOK (skipped=1)\n", "log count contradicts exit 1 (parsed: 149 tests, 1 skipped, 0 failed); going by exit 1"),
            ("ok-101.log", 101, "test result: ok. 5 passed; 0 failed; 0 ignored\n", "log count contradicts exit 101 (parsed: 5 tests, 0 failed); going by exit 101"),
            ("agree-1.log", 1, "Ran 10 tests in 0.250s\n\nFAILED (failures=2)\n", "10 tests (2 failed)"),
            ("zero-5.log", 5, "Ran 0 tests in 0.000s\n\nNO TESTS RAN\n", "0 tests"),
        ] {
            let end = inspect(name, code, log.as_bytes());
            let line = super::summary_for_exit(end.test_summary, code, end.zero_tests_fail);
            assert_eq!(line.as_deref(), Some(want), "{name}");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn node_test_fixture_tally_closed_by_fail_0_is_not_red_while_own_red_stays_red() {
        use super::{log_says_with_cmd, node_test_command, NodeTestCommand};
        let argv = |parts: &[&str]| parts.iter().map(|s| (*s).to_owned()).collect::<Vec<_>>();

        // Command classification: sole node --test jobs (direct or fail-fast setup && node --test) are Exclusive;
        // single wrappers stay Wrapper; pipes, non-fail-fast `;`, `||`, and other test runners stay Other.
        assert_eq!(node_test_command(&argv(&["node", "--test", "scripts/tests/ci-api-shards.test.mjs"])), NodeTestCommand::Exclusive);
        assert_eq!(node_test_command(&argv(&["node", "--test", "--test-name-pattern", "a|b", "scripts/tests/vitest-fixture.test.mjs"])), NodeTestCommand::Exclusive);
        assert_eq!(node_test_command(&argv(&["bash", "-lc", "pnpm install --frozen-lockfile >/dev/null && node --test scripts/tests/ci-api-shards.test.mjs"])), NodeTestCommand::Exclusive);
        assert_eq!(node_test_command(&argv(&["bash", "-lc", "set -euo pipefail; pnpm install --frozen-lockfile; node --test a.test.mjs"])), NodeTestCommand::Exclusive);
        assert_eq!(node_test_command(&argv(&["pnpm", "test:shards"])), NodeTestCommand::Wrapper);
        assert_eq!(node_test_command(&argv(&["bash", "-c", "printf 'hi\\n'"])), NodeTestCommand::Wrapper);
        assert_eq!(node_test_command(&argv(&["bash", "-c", "vitest run | tail -3; node --test a.test.mjs"])), NodeTestCommand::Other);
        assert_eq!(node_test_command(&argv(&["bash", "-c", "vitest run | tail -3 && node --test a.test.mjs"])), NodeTestCommand::Other);
        assert_eq!(node_test_command(&argv(&["bash", "-c", "vitest run; node --test a.test.mjs"])), NodeTestCommand::Other);
        assert_eq!(node_test_command(&argv(&["bash", "-c", "set -e; vitest run; node --test a.test.mjs"])), NodeTestCommand::Other);
        assert_eq!(node_test_command(&argv(&["bash", "-c", "node --test a.mjs | head -20; vitest run | tail -3; node --test b.mjs"])), NodeTestCommand::Other);
        assert_eq!(node_test_command(&argv(&["bash", "-c", "python3 -m unittest | tail -3; node --test a.mjs"])), NodeTestCommand::Other);
        assert_eq!(node_test_command(&argv(&["bash", "-c", "node --test a.mjs; node --test b.mjs"])), NodeTestCommand::Other);

        // Exact job_b1440d69ec85880d21353446 shape: node --test already running (`✔ ...`), vitest fixture prints
        // `Tests  1 failed | 3 passed (4)`, test passes (`✔ ...`), node --test closes `ℹ tests 29 / ℹ pass 29 / ℹ fail 0`.
        let witness = concat!(
            "✔ host and worker counts share one Fab allowance (2.836501ms)\n",
            " RUN  v4.1.0 /tmp/fabd-1000/gt-api-shard-fixture/apps/api\n",
            " ❯  source-census  census-b.test.mjs (1 test | 1 failed) 8ms\n",
            "   × real failure 7ms\n",
            " Test Files  1 failed | 3 passed (4)\n",
            "      Tests  1 failed | 3 passed (4)\n",
            "   Start at  02:11:47\n",
            "   Duration  286ms\n",
            "✔ filtered API unions the native unfiltered census once (12560.464309ms)\n",
            "ℹ tests 29\n",
            "ℹ suites 0\n",
            "ℹ pass 29\n",
            "ℹ fail 0\n",
            "ℹ cancelled 0\n",
            "ℹ skipped 0\n",
            "ℹ todo 0\n",
            "ℹ duration_ms 131089.854958\n",
            "fabd-node: this job's own layer over its prepared packages held 436424704 bytes, in memory\n",
        );
        assert_eq!(log_says(witness.as_bytes(), false), None, "{witness}");
        assert_eq!(log_says_with_cmd(witness.as_bytes(), false, NodeTestCommand::Exclusive), None, "{witness}");
        // Even bracketed text stays red when the command itself ran another runner or a compound pipe/`;` script.
        assert!(log_says_with_cmd(witness.as_bytes(), false, NodeTestCommand::Other).is_some_and(|l| l.failed && l.reason.contains("1 failed")));

        // Single-test filtered `node --test` where the fixture runs in test #1 (no prior `✔` line):
        // green for an Exclusive `node --test` command, still red for Wrapper/Other (indistinguishable from `vitest; node --test`).
        let first_test_fixture = concat!(
            " RUN  v4.1.0 /tmp/fabd-1000/gt-api-shard-fixture/apps/api\n",
            " Test Files  1 failed | 3 passed (4)\n",
            "      Tests  1 failed | 3 passed (4)\n",
            "✔ filtered API unions the native unfiltered census once (12560.464309ms)\n",
            "ℹ tests 1\n",
            "ℹ suites 0\n",
            "ℹ pass 1\n",
            "ℹ fail 0\n",
        );
        assert_eq!(log_says_with_cmd(first_test_fixture.as_bytes(), false, NodeTestCommand::Exclusive), None, "{first_test_fixture}");
        assert!(log_says_with_cmd(first_test_fixture.as_bytes(), false, NodeTestCommand::Wrapper).is_some_and(|l| l.failed && l.reason.contains("1 failed")));
        assert!(log_says_with_cmd(first_test_fixture.as_bytes(), false, NodeTestCommand::Other).is_some_and(|l| l.failed && l.reason.contains("1 failed")));

        // TAP reporter (`--test-reporter=tap`) bracketing a vitest fixture inside a passing node --test run.
        let tap_fixture = concat!(
            "TAP version 13\n",
            "# Subtest: filtered API\n",
            "      Tests  1 failed | 3 passed (4)\n",
            "ok 1 - filtered API\n",
            "1..1\n",
            "# tests 1\n",
            "# suites 0\n",
            "# pass 1\n",
            "# fail 0\n",
        );
        assert_eq!(log_says(tap_fixture.as_bytes(), false), None, "{tap_fixture}");

        // EndLog::inspect end-to-end with job_b1440d69ec85880d21353446's exact argv and exit 0.
        let dir = std::env::temp_dir().join(format!("fab-log-says-17979-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("job_b1440d69.log");
        std::fs::write(&path, first_test_fixture).expect("write log");
        let out: Result<crate::engine::ExecutionOutput, ()> = Ok(crate::engine::ExecutionOutput {
            exit_code: 0, log_path: path.to_string_lossy().into_owned(), cancelled: false, overrun: false, reserved_cpus: Vec::new(), cpu_s: None,
        });
        let cmd = node_test_command(&argv(&["bash", "-lc", "pnpm install --frozen-lockfile >/dev/null && node --test scripts/tests/ci-api-shards.test.mjs"]));
        let end = super::EndLog::inspect(&out, &[], cmd);
        assert!(!end.failed && end.reason.is_none(), "failed={} reason={:?}", end.failed, end.reason);
        let bad_cmd = node_test_command(&argv(&["bash", "-lc", "vitest run | tail -3; node --test scripts/tests/ci-api-shards.test.mjs"]));
        let bad_end = super::EndLog::inspect(&out, &[], bad_cmd);
        assert!(bad_end.failed && bad_end.reason.as_deref().is_some_and(|r| r.contains("1 failed")), "failed={} reason={:?}", bad_end.failed, bad_end.reason);
        std::fs::remove_dir_all(&dir).ok();

        // Real red closing summaries of a runner's own stay red (even under Exclusive when node --test itself fails
        // or prints a red after its closing block, or when cancelled > 0 / zero tests / stray `# fail 0`).
        for (cmd, log, said) in [
            (NodeTestCommand::Exclusive, "✔ ok test (1ms)\n✖ broken test (2ms)\nℹ tests 2\nℹ pass 1\nℹ fail 1\n", "fail 1"),
            (NodeTestCommand::Exclusive, "ℹ tests 10\nℹ pass 9\nℹ fail 1\n✔ ok (1ms)\nℹ tests 1\nℹ pass 1\nℹ fail 0\n", "fail 1"),
            (NodeTestCommand::Exclusive, "✔ ok (1ms)\nℹ tests 1\nℹ pass 1\nℹ fail 0\n      Tests  1 failed | 3 passed (4)\n", "1 failed"),
            (NodeTestCommand::Exclusive, "      Tests  1 failed | 3 passed (4)\n✖ broken (2ms)\nℹ tests 1\nℹ pass 1\nℹ fail 0\n", "1 failed"),
            (NodeTestCommand::Exclusive, "      Tests  1 failed | 3 passed (4)\nℹ tests 1\nℹ pass 1\nℹ fail 0\nℹ cancelled 1\n", "1 failed"),
            (NodeTestCommand::Exclusive, "      Tests  1 failed | 3 passed (4)\nℹ tests 0\nℹ pass 0\nℹ fail 0\n", "1 failed"),
            (NodeTestCommand::Exclusive, "      Tests  1 failed | 3 passed (4)\n# fail 0\n", "1 failed"),
            (NodeTestCommand::Wrapper, " Test Files  1 failed | 3 passed (4)\n      Tests  1 failed | 3 passed (4)\n   Duration  286ms\n", "1 failed"),
            (NodeTestCommand::Wrapper, "✔ a (1ms)\nℹ tests 1\nℹ pass 1\nℹ fail 0\n      Tests  1 failed | 3 passed (4)\n✔ b (1ms)\nℹ tests 1\nℹ pass 1\nℹ fail 0\n", "1 failed"),
            (NodeTestCommand::Other, "Ran 10 tests in 0.250s\n\nFAILED (failures=1)\nℹ tests 1\nℹ pass 1\nℹ fail 0\n", "FAILED (failures=1)"),
            (NodeTestCommand::Other, "=== 1 failed, 2 passed in 0.50s ===\nℹ tests 1\nℹ pass 1\nℹ fail 0\n", "1 failed"),
        ] {
            assert!(log_says_with_cmd(log.as_bytes(), false, cmd).is_some_and(|l| l.failed && l.reason.contains(said)), "{cmd:?}\n{log}");
        }
    }
}
