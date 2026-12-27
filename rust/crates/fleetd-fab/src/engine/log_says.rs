//! What the end of a job's log says that its exit does not. A script ending in `; echo rc=$?` or `| tail` exits 0 over a
//! failed test, so the job reads green. The answer quotes the log and judges nothing: a step may be meant to fail.
//! And a job that failed because it had no docker reads as its own red.

use fleetd_infra::regex::Regex;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::sync::LazyLock;

use super::{disk_full_line, full_disk_end, ExecutionOutput};
use crate::job_kinds::StepUse;

/// How much of an ended attempt's log fabd reads for what it says.
pub(super) const LOG_END_BYTES: usize = 65_536;

pub(super) const WIDE_END_BYTES: usize = 1 << 20;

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
    pub(super) box_refused: bool,
    pub(super) only_red: Option<String>,
    pub(super) disk_full_hit: Option<String>,
    pub(super) full_disk_end: Option<String>,
    pub(super) reason: Option<String>,
    pub(super) failed: bool,
    pub(super) zero_tests_fail: bool,
    pub(super) test_summary: Option<String>,
    pub(super) tests_ran: Option<usize>,
}

impl EndLog {
    /// `filters`: the names each `cargo test` of the job's command filters by.
    pub(super) fn inspect<E>(run_result: &Result<ExecutionOutput, E>, filters: &[Vec<String>]) -> Self {
        let Ok(o) = run_result else { return Self::default() };
        let wide = read_log_tail(&o.log_path, WIDE_END_BYTES);
        if o.cancelled || o.overrun { return Self { wide, ..Self::default() }; }
        let wide_cut = wide.len() == WIDE_END_BYTES;
        let buf = &wide[wide.len().saturating_sub(LOG_END_BYTES)..];
        let only_red = crate::reds_first::only_red(buf);
        let summary = test_summary(&wide, wide_cut);
        let (test_summary, tests_ran) = match summary {
            Some(s) => (Some(s.line), Some(s.ran)),
            None => (None, None),
        };
        let (lacks_tool, lacks_tool_move, disk_full_hit, full_disk_end, reason, failed, zero_tests_fail) = if o.exit_code != 0 {
            let move_ok = matches!(o.exit_code, 126 | 127) && missing_tool_in_log(buf);
            (no_tool(o.exit_code, buf), move_ok, disk_full_line(buf), full_disk_end(buf), no_docker(buf).or_else(|| no_namespace(buf)).or_else(|| no_kvm(buf)), false, false)
        } else {
            match with_empty_filter(log_says(&wide, wide_cut), &wide, wide_cut, filters) {
                Some(ls) => (false, false, None, None, Some(ls.reason), ls.failed, ls.zero_tests_fail),
                None => (false, false, None, None, None, false, false),
            }
        };
        let box_refused = o.exit_code == 97 && box_refused(buf);
        Self { wide, lacks_tool, lacks_tool_move, box_refused, only_red, disk_full_hit, full_disk_end, reason, failed, zero_tests_fail, test_summary, tests_ran }
    }
}

/// `job.get` carries it as the job's reason and `job.wait` prints it on one line.
const MAX_CHARS: usize = 200;
const RED_ON_PURPOSE_PREFIX: &str = "red on purpose: ";
/// Appended to a log-failed refusal reason so a seat running an intentional dual proof sees the opt-out.
const RED_ON_PURPOSE_HINT: &str = "; intentional red? print \"red on purpose: NAME\" at end";
/// Appended to a TEST-kind count-0 failure reason so an intentional empty filter sees the opt-out.
pub(super) const ZERO_TESTS_HINT: &str = "; meant 0 tests? print \"red on purpose: NAME\" at end";

/// Whether `tail` carries a shell or OS diagnostic that a required command/tool could not be found or executed.
/// Used with exit 126/127 to distinguish a box lacking a tool from a script explicitly exiting 127 with its own error.
pub(super) fn missing_tool_in_log(tail: &[u8]) -> bool {
    static MISSING: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)command not found|:\s+not found\b|(?:is|may) not (?:be )?installed|no such (?:command|subcommand|file or directory)|permission denied|exec format error").unwrap()
    });
    MISSING.is_match(&String::from_utf8_lossy(tail))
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

/// What to do, when `tail` holds a line of a docker client that found no docker. For a failed job that ran without the
/// node's socket (`fab.docker_requires_ask`): one that had it failed on something else.
pub(super) fn no_docker(tail: &[u8]) -> Option<String> {
    static LOST: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"(?i)cannot connect to the docker daemon|failed to connect to the docker api|docker\.sock\b.*(?:no such file|enoent|could not connect)|\bdocker: (?:command )?not found").unwrap()
    });
    LOST.is_match(&String::from_utf8_lossy(tail))
        .then(|| "its log says docker could not be reached: a job has the node's docker only when it asks. To ask, add --docker to the fab command (it needs the right job.docker)".to_owned())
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct TestSummary {
    pub(super) ran: usize,
    pub(super) failed: usize,
    pub(super) line: String,
}

fn plural(n: usize, one: &str, many: &str) -> String {
    if n == 1 { format!("1 {one}") } else { format!("{n} {many}") }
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

fn format_unit_summary(units: &[(String, usize)], unnamed_ran: usize, total_ran: usize, unit_one: &str, unit_many: &str) -> String {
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
        let mut s = plural(total_ran, "test", "tests");
        if !nonzero.is_empty() && nonzero.len() <= 4 {
            let parts: Vec<String> = nonzero.iter().map(|(c, n)| format!("{n} in {c}")).collect();
            s.push_str(&format!(" ({})", parts.join(", ")));
        }
        s
    } else if nonzero.len() <= 5 {
        let mut parts = Vec::with_capacity(nonzero.len());
        for (i, (c, n)) in nonzero.iter().enumerate() {
            if i == 0 {
                parts.push(format!("{} in {c}", plural(*n, "test", "tests")));
            } else {
                parts.push(format!("{n} in {c}"));
            }
        }
        parts.join(", ")
    } else {
        format!("{} across {}", plural(total_ran, "test", "tests"), plural(nonzero.len(), unit_one, unit_many))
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

fn test_summary_text(text: &str, cut: bool) -> Option<TestSummary> {
    static CARGO: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"test result: (?:ok|FAILED)\. ([0-9]+) passed; ([0-9]+) failed").unwrap());
    static GO: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^--- (PASS|FAIL): ").unwrap());
    static GO_PKG: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(ok|FAIL)\s+(\S+)\s+(.*)$").unwrap());
    static GO_EMPTY: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\[no tests to run\]").unwrap());

    let mut programs: Vec<(Option<String>, Option<usize>)> = if cut { vec![(None, None)] } else { Vec::new() };
    let mut current: Option<usize> = cut.then_some(0);
    let mut cargo_failed = 0usize;

    let mut go_pkgs: Vec<(String, usize)> = Vec::new();
    let (mut go_ran, mut go_failed, mut go_pending_ran, mut go_nonverbose_ok, mut saw_go) = (0usize, 0usize, 0usize, 0usize, false);

    for raw in text.lines().skip(usize::from(cut)) {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if let Some(crate_name) = cargo_crate_name(trimmed) {
            current = Some(programs.len());
            programs.push((Some(crate_name), None));
            continue;
        }
        if let Some(c) = CARGO.captures(line) {
            let passed: usize = c[1].parse().unwrap_or(0);
            let failed: usize = c[2].parse().unwrap_or(0);
            let n = passed + failed;
            // Under a Running line only a line that starts as libtest's own counts: any other is quoted in a failure's text.
            match current {
                Some(i) if line.starts_with("test result:") => programs[i].1 = Some(n),
                Some(_) => continue,
                None => programs.push((None, Some(n))),
            }
            cargo_failed += failed;
            continue;
        }
        if let Some(c) = GO.captures(trimmed) {
            saw_go = true;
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
                add_unit_count(&mut go_pkgs, pkg, 0);
                go_pending_ran = 0;
            } else if go_pending_ran > 0 {
                saw_go = true;
                add_unit_count(&mut go_pkgs, pkg, go_pending_ran);
                go_pending_ran = 0;
            } else if &c[1] == "ok" {
                go_nonverbose_ok += 1;
            }
            continue;
        }
        if GO_EMPTY.is_match(line) {
            saw_go = true;
        }
    }

    let mut cargo_crates: Vec<(String, usize)> = Vec::new();
    let (mut cargo_ran, mut unnamed_cargo_ran, mut saw_cargo) = (0usize, 0usize, false);
    for (name, n) in programs {
        let Some(n) = n else { continue };
        saw_cargo = true;
        cargo_ran += n;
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
    let mut line = if saw_cargo && !saw_go {
        format_unit_summary(&cargo_crates, unnamed_cargo_ran, cargo_ran, "crate", "crates")
    } else if saw_go && !saw_cargo {
        format_unit_summary(&go_pkgs, go_pending_ran, go_ran, "package", "packages")
    } else {
        plural(total_ran, "test", "tests")
    };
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

/// `exit 0, but the end of this log says: ...`, or None when the last LOG_END_BYTES of `read` hold no red. `read` is the
/// last bytes of the log, and the count of tests that ran is taken over all of it. `cut` says it starts inside the log, so
/// its first line may be the rest of a longer one and is not read.
pub(super) fn log_says(read: &[u8], cut: bool) -> Option<LogSays> {
    static COLOUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    // pytest; vitest and jest; playwright; node --test. Each is the runner's own summary line.
    static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:=+ )?([1-9]\d* failed)\b.* in \d|^ *Tests:? +([1-9]\d* failed)\b|^ +([1-9]\d* failed)$|^(?:ℹ|#) (fail [1-9]\d*)$").unwrap()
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
    let (mut cargo, mut cargo_err, mut go, mut go_pkg) = (0usize, false, 0usize, 0usize);
    let (mut no_target, mut compile_err, mut debug_id): (Option<String>, Option<String>, Option<String>) = (None, None, None);
    let (mut test_quoted, mut rc_quoted) = (Vec::<String>::new(), Vec::<String>::new());
    let (mut gate_done, mut gate_green, mut gate_red, mut red_on_purpose) = (false, false, false, false);
    for &line in &lines {
        if let Some(part) = line.strip_prefix("land-gate: ") {
            gate_done |= part == "done";
            if let Some((_, rc)) = part.strip_prefix("part ").and_then(|p| p.split_once(" exit ")) {
                if rc == "0" { gate_green = true } else { gate_red = true }
            }
        } else if let Some(why) = line.strip_prefix(RED_ON_PURPOSE_PREFIX) {
            if !why.trim().is_empty() { red_on_purpose = true; }
        } else if line.starts_with("test result: FAILED") {
            cargo += 1;
        } else if line.starts_with("error: test failed, to rerun pass") {
            cargo_err = true;
        } else if let Some(c) = NO_TEST_TARGET.captures(line) {
            if no_target.is_none() { no_target = Some(c[1].to_owned()); }
        } else if let Some(c) = COMPILE_ERR.captures(line) {
            if compile_err.is_none() { compile_err = Some(c[1].to_owned()); }
        } else if line.starts_with("--- FAIL: ") {
            go += 1;
        } else if GO_PKG_FAIL.is_match(line) {
            go_pkg += 1;
        } else if let Some(id) = line.strip_prefix("[fab.test.failure_debug] ") {
            if debug_id.is_none() && !id.trim().is_empty() { debug_id = Some(id.trim().to_owned()); }
        } else if let Some(said) = SUMMARY.captures(line).and_then(|c| c.iter().skip(1).flatten().next().map(|m| m.as_str()))
            .or_else(|| UNITTEST.captures(line).map(|c| c.get(1).unwrap().as_str()))
        {
            if !test_quoted.iter().any(|q| q == said) { test_quoted.push(said.to_owned()); }
        }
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
    let has_runner_red = cargo > 0 || cargo_err || no_target.is_some() || compile_err.is_some()
        || go > 0 || go_pkg > 0 || !test_quoted.is_empty();
    let has_any_red = has_runner_red || debug_id.is_some() || !rc_quoted.is_empty();
    let failed = has_any_red && !red_on_purpose;
    // A test job whose log's own count is 0 ran nothing: a filter that matched nothing ends 0 and reads green.
    if !has_any_red && test_summary(read, cut).is_some_and(|s| s.ran == 0) {
        return Some(LogSays {
            reason: "no test ran (count 0): a filter that matched nothing runs nothing and ends 0, so this job proved nothing".into(),
            failed: false,
            zero_tests_fail: !red_on_purpose,
        });
    }
    let mut items: Vec<String> = Vec::new();
    if cargo > 0 { items.push(format!("test result: FAILED ({cargo})")); }
    else if cargo_err { items.push("error: test failed".to_owned()); }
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
    // The red tests of the lane's last run go first, each in a cargo test of their own (failure_debug.sh).
    if text.contains("[fab.test.reds_first] first ") { calls.drain(..calls.len().saturating_sub(filters.len())); }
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
    use super::{cargo_phases, log_says, test_summary};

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

        let quoted = b"running 1 test\n  \"error: could not compile `fake` (lib)\"\ntest prints_compile_err ... ok\ntest result: ok. 1 passed; 0 failed; 0 ignored\n";
        assert_eq!(log_says(quoted, false), None);

        let gate = b"error: could not compile `fixture` (lib)\nland-gate: part cargo-test exit 0\nland-gate: done\n";
        assert_eq!(log_says(gate, false), None);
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

        // 0 tests in a single named crate vs across multiple crates.
        let zero_one = "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/fleetd-planner/bff653d0ed2ff95b/out/suite-bff653d0ed2ff95b)\n\nrunning 0 tests\n\ntest result: ok. 0 passed; 0 failed; 0 ignored; 0 measured; 783 filtered out; finished in 0.00s\n";
        let got = test_summary(zero_one.as_bytes(), false).expect("zero single crate");
        assert_eq!((got.ran, got.line.as_str()), (0, "0 tests in fleetd-planner"));
        assert!(log_says(zero_one.as_bytes(), false).is_some_and(|l| l.reason.starts_with("no test ran (count 0)")));

        // Failed tests include "(N failed)".
        let red = "     Running tests/suite.rs (/tmp/fab-sccache/target/debug/build/fleetd-chat/1111111122222222/out/suite-1111111122222222)\ntest result: FAILED. 2 passed; 1 failed; 0 ignored\n";
        let got = test_summary(red.as_bytes(), false).expect("red summary");
        assert_eq!((got.ran, got.failed, got.line.as_str()), (3, 1, "3 tests in fleetd-chat (1 failed)"));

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
        let reds = format!("[fab.test.reds_first] first the tests that were red\n{found}{empty}");
        assert!(said(&reds, false, &["gone"]).is_some_and(|l| l.reason.starts_with("no test ran in a, a-suite for gone ")), "{reds}");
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
        assert_eq!(test_summary(other_runner, false), None);

        assert!(super::missing_tool_in_log(b"bash: line 1: rustc: command not found\n"));
        assert!(super::missing_tool_in_log(b"sh: 1: cargo: not found\n"));
        assert!(super::missing_tool_in_log(b"bash: ./bin: Permission denied\n"));
        assert!(!super::missing_tool_in_log(b"custom assertion failed with status 127\n"));
    }
}
