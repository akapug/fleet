//! What the end of a job's log says that its exit does not. A script ending in `; echo rc=$?` or `| tail` exits 0 over a
//! failed test, so the job reads green. The answer quotes the log and judges nothing: a step may be meant to fail.
//! And a job that failed because it had no docker reads as its own red.

use fleetd_infra::regex::Regex;
use std::sync::LazyLock;

/// `job.get` carries it as the job's reason and `job.wait` prints it on one line.
const MAX_CHARS: usize = 200;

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

/// `exit 0, but the end of this log says: ...`, or None when `tail`, the last bytes of the log, holds no red. `cut` says
/// the tail starts inside the log, so its first line may be the rest of a longer one and is not read.
pub(super) fn log_says(tail: &[u8], cut: bool) -> Option<String> {
    static COLOUR: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap());
    // pytest; vitest and jest; playwright; node --test. Each is the runner's own summary line.
    static SUMMARY: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:=+ )?([1-9]\d* failed)\b.* in \d|^ *Tests:? +([1-9]\d* failed)\b|^ +([1-9]\d* failed)$|^(?:ℹ|#) (fail [1-9]\d*)$").unwrap()
    });
    // The whole line, or a passing check's own words ("ok   an unknown id is refused rc 1") would count.
    static RC: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^(?:rc [A-Za-z][\w.-]{0,39}[= ]|[A-Za-z][\w.-]{0,39} rc )[1-9]\d{0,2}$").unwrap()
    });
    let text = String::from_utf8_lossy(tail);
    let text = COLOUR.replace_all(&text, "");
    let (mut cargo, mut go, mut quoted) = (0usize, 0usize, Vec::<String>::new());
    let (mut gate_done, mut gate_green, mut gate_red) = (false, false, false);
    for line in text.lines().skip(usize::from(cut)).map(str::trim_end) {
        if let Some(part) = line.strip_prefix("land-gate: ") {
            gate_done |= part == "done";
            if let Some((_, rc)) = part.strip_prefix("part ").and_then(|p| p.split_once(" exit ")) {
                if rc == "0" { gate_green = true } else { gate_red = true }
            }
        } else if line.starts_with("test result: FAILED") {
            cargo += 1;
        } else if line.starts_with("--- FAIL: ") {
            go += 1;
        } else {
            let said = SUMMARY.captures(line).and_then(|c| c.iter().skip(1).flatten().next().map(|m| m.as_str()))
                .or_else(|| RC.is_match(line).then_some(line));
            if let Some(said) = said.filter(|s| !quoted.iter().any(|q| q == s)) { quoted.push(said.to_owned()); }
        }
    }
    // A land gate gives its own verdict per part, and its tests print planted reds.
    if gate_done && gate_green && !gate_red { return None; }
    let counted = [(cargo, "test result: FAILED"), (go, "--- FAIL")];
    let mut says = String::from("exit 0, but the end of this log says: ");
    let mut any = false;
    for item in counted.iter().filter(|(n, _)| *n > 0).map(|(n, what)| format!("{what} ({n})")).chain(quoted) {
        if says.chars().count() + item.chars().count() + 2 > MAX_CHARS { break; }
        if any { says.push_str(", "); }
        says.push_str(&item);
        any = true;
    }
    any.then_some(says)
}
