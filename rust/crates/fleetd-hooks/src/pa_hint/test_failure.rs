//! After a red test run the seat's next context holds the red itself: test, file:line, message, both values. What its
//! command filtered away is read from the fab job's own log on this host. A run whose output already shows it stays silent.
//! Only a failure from the runner that was actually invoked, or from a fab job's log read back by its job id
//! (`fab tail`, `fab job log`, a grep or script over the attempt log), counts.
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use fleetd_infra::shell;
use serde_json::{Map, Value};

use super::red;

// Bound both the error text lowercased for exit detection and each output tail searched for a name.
const OUTPUT_WINDOW_BYTES: usize = 64 * 1024;
// Reject oversized commands intact: parsing a prefix could hide the actual final runner.
const MAX_COMMAND_BYTES: usize = 16 * 1024;
// The shell reader's nesting bound for each read, the command and any `sh -c` script followed below.
const MAX_SHELL_DEPTH: usize = 4;
// How many `sh -c '<script>'` levels the runner is followed into: `fab test -- bash -c '...'` needs one.
const MAX_SCRIPT_NESTING: usize = 2;
// Shells report interruption as 128 + SIGINT, not a failed test.
const SIGINT_EXIT: i64 = 130;
// Keep the inline hint short without truncating the selector into a different test name.
const MAX_SELECTOR_BYTES: usize = 256;
// A job log is read head (fab's checkout line) and tail (the runners' failure sections), in pieces, and dropped whole
// once the time is up, all of a call's logs together: the answer waits for them, so a slow disk costs the note, never the call.
const LOG_HEAD_BYTES: u64 = 8 * 1024;
// Shared by all of a call's logs: it bounds the parse as the time bounds the read. In 110 replayed calls no red
// told from a log stood more than 100 KB from its end.
const LOG_TAIL_BYTES: u64 = 256 * 1024;
const LOG_PIECE_BYTES: usize = 128 * 1024;
const LOG_BUDGET: Duration = Duration::from_millis(40);
// A command to run again is copied whole or not at all; a longer one is named by its filter.
const MAX_AGAIN_BYTES: usize = 400;
// A command can name many jobs; the note tells one red.
const MAX_JOBS: usize = 4;
/// The note's first word. Its other lines are indented, so the settled answer can find the whole note again.
pub(crate) const NOTE: &str = "red: ";
const WHOSE: &str = "  whose red: ";
/// The line a red fab test job ends with: the command that runs its red tests alone (fleetd-fab's failure_debug.sh). The note
/// carries it, for the reader who cut the end of the log off.
const ONLY_RED: &str = "[fab.test.command] only the red again";
const AGAIN: &str = "  only the red again";

/// Advice only. `caller` is the call's own environment (`Call::peer_environ`). The answer adapter decides whether the note reaches
/// this harness.
pub(crate) fn note(
    config: &crate::chains::ChainConfig,
    caller: &BTreeMap<String, String>,
    assistant: &[String],
    payload: &Map<String, Value>,
    failure_event: bool,
    pending: &crate::settle::prompt::PendingHints,
) -> Option<(String, crate::settle::prompt::HintReservation)> {
    if !config
        .settings
        .get("assistant.test_failure_hint")
        .or_else(|| crate::facts::catalog_default("assistant.test_failure_hint"))?
        .as_bool()?
    {
        return None;
    }
    let run = run(payload, failure_event, &config.state_root)?;
    let home = config.environ.get("HOME").map(String::as_str);
    let results = || crate::settle::expand_dir(&config.global_dir, &config.settings, home, "fabd_node.root", None).join("state/results");
    let word = |w: &String| !w.is_empty() && w.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./+-".contains(&b));
    let debugger = (!assistant.is_empty() && assistant.iter().all(word)).then(|| assistant.join(" "));
    let (mut names, mut job) = (Vec::new(), None);
    let told = run.tell(results, debugger.as_deref(), &mut names, &mut job);
    let dir = crate::settle::inject_seen_dir(&config.global_dir, &config.settings, home);
    // Of a red the output already shows whole, only its name stands above the line that says whose it is.
    let note = told.clone().or_else(|| Some(head(names.first()?, "", names.len())))?;
    let hold = pending.reserve(&dir, payload, &note)?;
    let whose = super::whose_red::line(config, caller, payload, &names, run.jobs.is_empty(), job.as_deref()).map(|l| format!("\n{WHOSE}{l}"));
    let again = run.again(results, job.as_deref()).map(|l| format!("\n{AGAIN}{l}"));
    (told.is_some() || whose.is_some() || again.is_some()).then(|| (format!("{note}{}{}", whose.unwrap_or_default(), again.unwrap_or_default()), hold))
}

fn head(test: &str, place: &str, count: usize) -> String {
    let of = if count > 1 { format!(" (1 of {count} red)") } else { String::new() };
    format!("{NOTE}{test}{place}{of}")
}

/// The whole note in a delivered answer's context: its first line and the indented lines under it, but for the line that says
/// whose red it is, whose ages change with every run, and the one with the command.
pub(crate) fn delivered(context: &str) -> Option<String> {
    let mut lines = context.lines().skip_while(|l| !l.starts_with(NOTE));
    let head = lines.next()?;
    Some(std::iter::once(head).chain(lines.take_while(|l| l.starts_with("  ")).filter(|l| !l.starts_with(WHOSE) && !l.starts_with(AGAIN))).collect::<Vec<_>>().join("\n"))
}

struct Run<'a> {
    /// The answer's own texts, without colour codes.
    texts: Vec<String>,
    /// The runner's failure is proved by its exit or its own summary. Unproved, the job's log has to show it.
    proved: bool,
    jobs: Vec<String>,
    /// The command that ran, read through the trap wrapper, and whether it ran the job itself or only read its log.
    command: std::borrow::Cow<'a, str>,
    ran: bool,
}

impl Run<'_> {
    /// What the output leaves out of the first failure; `names` gets every test this run is proved to have failed, and `of` the
    /// job that failed them: the one whose log says so, else the only one named.
    fn tell(&self, results: impl Fn() -> PathBuf, debugger: Option<&str>, names: &mut Vec<String>, of: &mut Option<String>) -> Option<String> {
        *of = self.jobs.first().filter(|_| self.jobs.len() == 1).cloned();
        let mut seen: Vec<red::Reds> = self.texts.iter().map(|t| red::read(tail(t))).collect();
        let told = seen.iter().find_map(|r| r.told()).cloned();
        let mut shown: Vec<String> = Vec::new();
        for name in seen.iter().flat_map(|r| &r.names) {
            if !shown.contains(name) {
                shown.push(name.clone());
            }
        }
        if self.proved {
            names.clone_from(&shown);
        }
        if told.as_ref().is_some_and(red::Red::valued) {
            return None;
        }
        let by = Instant::now() + LOG_BUDGET;
        let logs = || self.jobs.iter().map_while(|job| (Instant::now() < by).then(|| job_log(&results().join(job), LOG_TAIL_BYTES / self.jobs.len() as u64, by).map(|log| (job, log)))).flatten().map(|(job, log)| (red::read(&log), log, job));
        // Of several jobs, the one whose failure the output names; else the first that is red.
        let mut red_logs: Vec<_> = logs().filter(|(r, log, _)| !r.names.is_empty() && (self.proved || window(log).any(|l| Runner::JobLog.failed(l)))).collect();
        let at = red_logs.iter().position(|(r, ..)| r.names.iter().any(|n| shown.iter().any(|s| red::same(n, s)))).unwrap_or(0);
        let log = (at < red_logs.len()).then(|| red_logs.swap_remove(at)).map(|(red, _, job)| {
            *of = Some(job.clone());
            red
        });
        if log.is_none() && !self.proved {
            return None;
        }
        if let Some(log) = &log {
            names.clone_from(&log.names);
        }
        let count = names.len();
        let from_log = log.is_some();
        seen.splice(0..0, log);
        let mut red = seen.iter().filter(|r| r.told().is_some()).chain(&seen).find_map(red::Reds::first)?;
        let known = told.is_some();
        // Nothing the output did not say already is worth a line.
        let again = seen.iter().skip(usize::from(from_log)).find_map(red::Reds::first).is_some_and(|r| r.place == red.place && r.message == red.message);
        if let Some(told) = told {
            // The output shows the failure but no values: only the values are news.
            if !red.valued() || !red::same(&red.test, &told.test) {
                red = red::Red { message: Vec::new(), ..told };
            }
        }
        // The message is nowhere: the command's own filter cut it, in the job too. The whole text is one run away.
        let cut = (!known && !red.has_message()).then(|| self.cut(from_log)).flatten();
        let ask = debugger.filter(|_| cut.is_none() && !red.valued()).and_then(|d| Some(format!("  values: {d} debug --test {}", selector(&seen, &red.test)?)));
        if ask.is_none() && cut.is_none() && (again || red.message.is_empty() && (known || red.place.is_none())) {
            return None;
        }
        let place = red.place.map(|p| format!(" at {p}")).unwrap_or_default();
        Some(std::iter::once(head(&red.test, &place, count)).chain(red.message.iter().map(|l| format!("  {l}"))).chain(cut).chain(ask).collect::<Vec<_>>().join("\n"))
    }

    // What the job's last lines say after ONLY_RED, from the output or else from the end of the job's log.
    fn again(&self, results: impl Fn() -> PathBuf, job: Option<&str>) -> Option<String> {
        let said = |text: &str| window(text).filter_map(|l| l.strip_prefix(ONLY_RED)).last().map(str::to_owned);
        self.texts.iter().find_map(|t| said(t)).or_else(|| said(&job_log(&results().join(job?), OUTPUT_WINDOW_BYTES as u64, Instant::now() + LOG_BUDGET)?))
    }

    // One line that says why no message is here, with the run that shows it. A job's log not on this host may hold it.
    fn cut(&self, from_log: bool) -> Option<String> {
        if !self.ran {
            return from_log.then(|| "  no message in the job's log either: run that job again without the filter in its command".to_owned());
        }
        if !from_log && !self.jobs.is_empty() {
            return None;
        }
        let (whole, filter) = super::unfilter::unfiltered(&self.command)?;
        Some(if whole.len() <= MAX_AGAIN_BYTES && !whole.contains('\n') {
            format!("  its message was cut by this command's own filter; run: {whole}")
        } else {
            let filter: String = filter.chars().take(80).filter(|c| *c != '\n').collect();
            format!("  its message was cut by this command's own `{filter}`; run it again without that")
        })
    }
}

// The test as the debugger takes it, one shell word: fab's own selector line for it, else the runner's name. Vitest's
// holds spaces and needs quotes.
fn selector(seen: &[red::Reds], test: &str) -> Option<String> {
    let ids = seen.iter().filter_map(|r| r.id.as_deref()).filter(|id| red::same(id, test));
    ids.chain([test]).find_map(quoted)
}

fn quoted(test: &str) -> Option<String> {
    let vitest = test.len() <= MAX_SELECTOR_BYTES && !test.starts_with('-') && !test.contains('\n') && (test.contains(".test.") || test.contains(".spec."));
    safe(test).map(str::to_owned).or_else(|| vitest.then(|| format!("'{}'", test.replace('\'', r"'\''"))))
}

// The newest attempt's log of one job, where fabd keeps it on this host; on another host there is none to read.
fn job_log(dir: &Path, tail: u64, by: Instant) -> Option<String> {
    // fail-open-allow: the note is advice; a log that cannot be read is the same as a job run elsewhere
    let logs = std::fs::read_dir(dir).ok()?.filter_map(|e| {
        let e = e.ok()?;
        let name = e.file_name();
        let named = name.to_str().is_some_and(|n| n.starts_with("att_") && n.ends_with(".log"));
        let meta = e.metadata().ok().filter(|m| named && m.is_file())?;
        Some((meta.modified().ok()?, meta.len(), e.path()))
    });
    let (_, len, path) = logs.max()?;
    // fail-open-allow: as above
    let mut file = std::fs::File::open(path).ok()?;
    let mut text = Vec::new();
    let start = len.saturating_sub(tail);
    if start > 0 {
        file.by_ref().take(LOG_HEAD_BYTES.min(start)).read_to_end(&mut text).ok()?;
        text.push(b'\n');
        file.seek(SeekFrom::Start(start)).ok()?;
    }
    let mut piece = vec![0; LOG_PIECE_BYTES];
    let mut rest = file.take(tail);
    loop {
        match rest.read(&mut piece).ok()? {
            0 => return Some(red::plain(&String::from_utf8_lossy(&text))),
            n => text.extend_from_slice(&piece[..n]),
        }
        if Instant::now() > by {
            return None;
        }
    }
}

/// `trap_root`: the hook chain's state root, whose hub-cost trap wrapper hides the seat's command (crate::hubcost).
fn run<'a>(payload: &'a Map<String, Value>, failure_event: bool, trap_root: &Path) -> Option<Run<'a>> {
    if payload.get("tool_name")? != "Bash" {
        return None;
    }
    // Match settle/record's response and exit aliases, but never infer failure from output alone.
    let resp = payload
        .get("tool_response")
        .or_else(|| payload.get("tool_result"))
        .unwrap_or(&Value::Null);
    for source in std::iter::once(payload).chain(resp.as_object()) {
        if ["is_interrupt", "interrupted"]
            .iter()
            .any(|&k| source.get(k).is_some_and(|v| !v.is_null() && v != false))
        {
            return None;
        }
    }
    // The record rung also recognizes the harness's `Exit code N` error line.
    // Its fallback lowercases the error, so bound that allocation before calling it.
    if failure_event
        && payload
            .get("error")
            .and_then(Value::as_str)
            .is_some_and(|s| s.len() > OUTPUT_WINDOW_BYTES)
    {
        return None;
    }
    let exit = crate::settle::record::event_exit(payload, Some(resp), failure_event);
    if exit == SIGINT_EXIT {
        return None;
    }
    let command = payload.get("tool_input")?.get("command")?.as_str()?;
    if command.len() > MAX_COMMAND_BYTES {
        return None;
    }
    let fields = [
        resp,
        &resp["stdout"],
        &resp["stderr"],
        &resp["output"],
        &resp["error"],
        payload.get("error").unwrap_or(&Value::Null),
    ];
    let texts: Vec<String> = fields.into_iter().filter_map(Value::as_str).map(red::plain).collect();
    // fab names its own job in the run's output, whatever script ran in it.
    let own: Vec<&str> = texts.iter().flat_map(|t| window(t)).filter_map(|l| job_ids(l.strip_prefix("fab: job ")?).next()).collect();
    let (runner, own_exit) = runner(command, trap_root).or_else(|| (!own.is_empty()).then_some((Runner::JobLog, false)))?;
    // The runner's own exit decides when the command returns it; a success is never overridden.
    if own_exit && exit == 0 {
        return None;
    }
    // A hidden exit counts as failed only on the runner's own failure summary, never on a name line alone.
    let proved = own_exit && exit > 0 || texts.iter().flat_map(|t| window(t)).any(|line| runner.failed(line));
    let ran = !own.is_empty() || !names_a_job(command);
    let mut jobs: Vec<String> = Vec::new();
    for job in own.into_iter().chain(job_ids(command)) {
        if jobs.len() < MAX_JOBS && !jobs.iter().any(|j| j == job) {
            jobs.push(job.to_owned());
        }
    }
    // Unproved, a job's log is worth reading only for a sign of red, or for a command that reads the job itself.
    let reads = || ["fab log ", "fab tail ", "fab job log ", "fab job wait ", "results/job_"].iter().any(|w| command.contains(w));
    let sign = |l: &str| l.contains("panicked at ") || l.ends_with(" ... FAILED") || l.starts_with("fab: job ") && l.contains(": FAILED");
    (proved || !jobs.is_empty() && (reads() || texts.iter().flat_map(|t| window(t)).any(sign))).then_some(Run {
        texts,
        proved,
        jobs,
        command: crate::hubcost::trap_payload(trap_root, command).map_or(command.into(), Into::into),
        ran,
    })
}

fn tail(text: &str) -> &str {
    let mut start = text.len().saturating_sub(OUTPUT_WINDOW_BYTES);
    while !text.is_char_boundary(start) {
        start += 1;
    }
    &text[start..]
}

// The trimmed lines of a text's tail. Failures are usually at the end. Never turn a clipped line into a name.
fn window(text: &str) -> impl Iterator<Item = &str> {
    let start = text.len().saturating_sub(OUTPUT_WINDOW_BYTES);
    text.as_bytes()[start..]
        .split(|&b| b == b'\n')
        .skip(usize::from(start != 0))
        .filter_map(|line| Some(std::str::from_utf8(line).ok()?.trim()))
}

#[derive(Clone, Copy)]
enum Runner {
    Cargo,
    Go,
    Pytest,
    Workspace,
    Vitest,
    /// A fab job's log, or a fab script that calls no runner by name: any runner's shapes, and its exit is never the runner's.
    JobLog,
}

// The runner and whether the command's exit is that runner's own. `None` when no recognised runner is called. The trap
// wrapper's `eval "$1"` returns the wrapped command's exit, so the wrapped command is read in its place.
fn runner(command: &str, trap_root: &Path) -> Option<(Runner, bool)> {
    let wrapped = crate::hubcost::trap_payload(trap_root, command);
    let command = wrapped.as_deref().unwrap_or(command);
    runner_in(command, MAX_SCRIPT_NESTING).or_else(|| names_a_job(command).then_some((Runner::JobLog, false)))
}

fn names_a_job(command: &str) -> bool {
    job_ids(command).next().is_some()
}

// The fab job ids in a text (`job_` and 24 hex digits, fleetd-fab's `job.submit`), the one word every
// read of a job's log carries: `fab tail NODE JOB`, `fab job log JOB`, a grep or a script over `results/JOB/att_*.log`.
// The command's text is searched whole, so a heredoc script's words count too.
fn job_ids(command: &str) -> impl Iterator<Item = &str> {
    const HEX: usize = 24;
    let bytes = command.as_bytes();
    command.match_indices("job_").filter_map(move |(at, _)| {
        let end = at + 4 + HEX;
        ((at == 0 || !is_word(bytes[at - 1]))
            && bytes.get(at + 4..end).is_some_and(|id| id.iter().all(|b| b.is_ascii_hexdigit()))
            && bytes.get(end).is_none_or(|&b| !is_word(b)))
        .then(|| &command[at..end])
    })
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

// The last top-level call, after nothing but `cd`s, decides the exit. When that call (bare or after `fab test --`)
// is `bash -c '<script>'`, the script decides it, so the script is read by the same rule. A runner anywhere else
// among the top-level calls (piped to `tail`, followed by `; echo`, its status kept for a later `exit $r`) still
// names the runner, but its exit is hidden, so only its own failure summary can show that it failed.
fn runner_in(command: &str, nesting: usize) -> Option<(Runner, bool)> {
    let read = shell::read(command, None, &Default::default(), MAX_SHELL_DEPTH);
    if read.unread.is_some() || read.commands.iter().any(|c| c.origin != "top" && c.origin != "shell-c") {
        return None;
    }
    let top: Vec<_> = read.commands.iter().filter(|c| c.origin == "top").collect();
    let (call, before) = top.split_last()?;
    let only_cd = before.iter().all(|c| c.program() == "cd");
    let found = |c: &shell::Command| -> Option<(Runner, bool)> {
        let words = run_words(c)?;
        match shell_script(words) {
            Some(script) => runner_in(script?, nesting.checked_sub(1)?),
            None => classify(words).map(|r| (r, true)),
        }
    };
    match found(call) {
        Some((r, own)) => Some((r, own && only_cd)),
        None => top.iter().find_map(|c| found(c)).map(|(r, _)| (r, false)),
    }
}

// The words a call runs: its own, or those after `fab test ... --`. `None` for any other fab verb.
fn run_words(call: &shell::Command) -> Option<&[shell::Word]> {
    if call.program() != "fab" {
        return Some(call.words.as_slice());
    }
    let (verb, options) = call.args().split_first()?;
    if verb.dynamic || verb.text != "test" {
        return None;
    }
    Some(&options[options.iter().position(|w| !w.dynamic && w.text == "--")? + 1..])
}

// `Some` when the words call `bash` or `sh`: then `Some(script)` only for a readable `-c` script.
fn shell_script(words: &[shell::Word]) -> Option<Option<&str>> {
    let (exe, args) = words.split_first()?;
    (!exe.dynamic && matches!(exe.text.rsplit('/').next()?, "bash" | "sh")).then(|| script(args))
}

fn classify(words: &[shell::Word]) -> Option<Runner> {
    let (exe, args) = words.split_first()?;
    if exe.dynamic {
        return None;
    }
    let mut args = args.iter().take_while(|w| !w.dynamic).map(|w| w.text.as_str());
    match exe.text.rsplit('/').next()? {
        "cargo" if args.find(|s| !s.starts_with('+')) == Some("test") => Some(Runner::Cargo),
        "go" if args.next() == Some("test") => Some(Runner::Go),
        "pytest" => Some(Runner::Pytest),
        "vitest" => Some(Runner::Vitest),
        "npx" | "pnpm" | "npm" | "yarn" if args.any(|s| s == "vitest") => Some(Runner::Vitest),
        "python" | "python3" if args.next() == Some("-m") && args.next() == Some("pytest") => Some(Runner::Pytest),
        "test-workspace" if exe.text == "scripts/test-workspace" || exe.text.ends_with("/scripts/test-workspace") => {
            Some(Runner::Workspace)
        }
        _ => None,
    }
}

// `-c '<script>'` with only harmless single-letter options bundled beside the `c` (`-lc`, `-ec`) and nothing after.
fn script(args: &[shell::Word]) -> Option<&str> {
    let [option, script] = args else { return None };
    let flags = option.text.strip_prefix('-').filter(|_| !option.dynamic)?;
    (!script.dynamic && flags.contains('c') && flags.bytes().all(|b| b"celx".contains(&b))).then_some(script.text.as_str())
}

impl Runner {
    // The runner's own summary of a failed run, read when the command hides the runner's exit.
    fn failed(self, line: &str) -> bool {
        let cargo = line.starts_with("test result: FAILED") || line.starts_with("error: test failed");
        let go = line.starts_with("--- FAIL:") || line.starts_with("FAIL\t") || line == "FAIL";
        match self {
            Self::Cargo => cargo,
            Self::Go => go,
            Self::Workspace => cargo || go,
            Self::JobLog => cargo || go || Self::Pytest.failed(line) || Self::Vitest.failed(line),
            Self::Vitest => red::vitest(line).is_some(),
            // `1 failed, 2 passed in 0.12s`, with or without the `=` rule around it.
            Self::Pytest => {
                let mut count = false;
                line.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()).any(|w| {
                    let hit = count && w == "failed";
                    count = w != "0" && w.bytes().all(|b| b.is_ascii_digit());
                    hit
                })
            }
        }
    }

}

// One literal shell word, never an option, glob, traversal or fragment of a quoted name.
fn safe(name: &str) -> Option<&str> {
    (name.len() <= MAX_SELECTOR_BYTES
        && name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
        && !name.contains("..")
        && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_:/.-".contains(&b)))
    .then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The test a proved failure's output names first, as the debugger takes it.
    fn selector(payload: &Map<String, Value>, failure_event: bool, trap_root: &Path) -> Option<String> {
        let run = run(payload, failure_event, trap_root).filter(|r| r.proved)?;
        let seen: Vec<_> = run.texts.iter().map(|t| red::read(tail(t))).collect();
        super::selector(&seen, seen.iter().find_map(|r| r.names.first())?)
    }

    #[test]
    fn named_failures_only() {
        for (cmd, line, expected) in [
            ("fab test --repo . -- cargo test -p x", "test a::b ... FAILED", "a::b"),
            ("fab test -- scripts/test-workspace", "test a ... FAILED", "a"),
            ("fab test --repo . -- bash -c 'cd rust && cargo test -p x'", "test a::b ... FAILED", "a::b"),
            ("timeout 900 fab test -- sh -lc 'cargo test'", "test a ... FAILED", "a"),
            ("bash -c 'cd rust && go test ./...'", "--- FAIL: TestOne (0.01s)", "TestOne"),
            ("go test ./...", "    --- FAIL: TestOne/sub (0.01s)", "TestOne/sub"),
            (
                "pytest -q",
                "FAILED tests/a.py::TestA::test_b - assertion",
                "tests/a.py::TestA::test_b",
            ),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":1,"stdout":line}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some(expected), "{cmd}");
        }
    }

    #[test]
    fn failure_event_never_overrides_success_or_interrupt() {
        let mut p =
            json!({"tool_name":"Bash", "tool_input":{"command":"cargo test"}, "error":"Exit code 101\ntest a ... FAILED"});
        assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None);
        assert_eq!(selector(p.as_object().unwrap(), true, Path::new("/nowhere")).as_deref(), Some("a"));
        for code in [0, 130] {
            p["error"] = json!(format!("Exit code {code}\ntest a ... FAILED"));
            assert_eq!(selector(p.as_object().unwrap(), true, Path::new("/nowhere")), None);
        }
        p["error"] = json!("Exit code 101\ntest a ... FAILED");
        for resp in [json!({"exit_code":0}), json!({"interrupted":true})] {
            p["tool_response"] = resp;
            assert_eq!(selector(p.as_object().unwrap(), true, Path::new("/nowhere")), None);
        }
    }

    #[test]
    fn hidden_exit_needs_the_runner_summary() {
        let cargo = "running 2 tests\ntest a::b ... FAILED\n\ntest result: FAILED. 1 passed; 1 failed";
        // Shapes whose exit is not the runner's own, as seats ran them: piped, kept for a later exit, or followed.
        let hidden = [
            r#"fab test --repo . -- bash -c 'cd rust && cargo test -p x 2>&1 | tail -30'"#,
            r#"fab test --repo . -- bash -c 'cd rust && set -o pipefail && cargo test -p x --no-fail-fast 2>&1 | grep -E "^test result|FAILED|panicked|^error" | tail -40'"#,
            r#"fab test --repo . -- bash -c 'NP=; IFS=:; for d in $PATH; do [ -x "$d/tool" ] || NP="$NP:$d"; done; unset IFS; export PATH="${NP#:}"; cd rust && set -o pipefail && cargo test -p x 2>&1 | grep -E "^test result|FAILED" | tail -60'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test -p x --test suite y 2>&1 | tail -30; exit ${PIPESTATUS[0]}'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test -p x --test suite y > /tmp/o.txt 2>&1; r=$?; grep -E "^test |^test result" -A3 /tmp/o.txt | tail -30; exit $r'"#,
            r#"fab test --repo . -- bash -c 'cargo test -p x --lib -- y --nocapture > /tmp/o.txt 2>&1; rc=$?; tail -30 /tmp/o.txt; grep -q "running 1 test" /tmp/o.txt || { echo NO_TEST_RAN; exit 3; }; echo RC=$rc; exit $rc'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test --offline -p x --tests y && cargo clippy --offline -p x --all-targets -- -D warnings'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test --offline -p x --lib y; cargo test --offline -p z --lib w'"#,
            r#"fab test --repo . -- bash -c 'cd rust && cargo test -p x 2>&1 | grep -E "^test result|FAILED" ; T=${PIPESTATUS[0]}; cargo clippy -p x -- -D warnings; exit $T'"#,
            "timeout 900 fab test -- cargo test -p x | tail -30",
            "cargo test 2>&1 | tail -30; echo RC=$?",
        ];
        for cmd in hidden {
            for code in [0, 1] {
                let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":code,"stdout":cargo}});
                assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some("a::b"), "{cmd} exit {code}");
                // A name line without the runner's own summary is never enough when the exit is hidden.
                let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":code,"stdout":"test a::b ... FAILED"}});
                assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None, "{cmd} exit {code} without a summary");
            }
        }
        for (cmd, out, expected) in [
            ("bash -c 'go test ./... | tail'", "--- FAIL: TestOne (0.01s)\nFAIL\tpkg/x\t0.1s", "pkg/x::TestOne"),
            ("pytest -q | tail -5", "FAILED tests/a.py::test_b - x\n1 failed, 2 passed in 0.1s", "tests/a.py::test_b"),
            ("fab test -- scripts/test-workspace | tail", "test a ... FAILED\nerror: test failed, to rerun pass --lib", "a"),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":0,"stdout":out}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some(expected), "{cmd}");
        }
        // The pytest name line alone is no summary.
        let p = json!({"tool_name":"Bash", "tool_input":{"command":"pytest | tail"}, "tool_response":{"exitCode":0,"stdout":"FAILED tests/a.py::test_b - x"}});
        assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None);
        // Output alone never counts without a recognised runner, and a runner's own success is never overridden.
        for cmd in ["cat log.txt", "fab test -- cat log.txt", "bash -c 'tail -30 o.txt'", "cargo test", "fab test -- bash -c 'cd rust && cargo test'"] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":0,"stdout":cargo}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None, "{cmd}");
        }
    }

    // A hub seat's call as PostToolUseFailure carried it: rules/hub_cost.ts wrapped it in a trap script the sweep had
    // already deleted. The wrapped command decides, wherever the script was.
    #[test]
    fn the_hub_cost_trap_wrapper_is_read_through() {
        let root = Path::new("/g/.state/hooks");
        let inner = r#"fab test --repo '"'"'/srv/pyfail'"'"' -- python3 -m pytest -q test_hint.py"#;
        let error = "Exit code 1\nfab: job j: FAILED node-a\nFAILED test_hint.py::test_hint_fires - assert 1 == 2\n1 failed in 0.02s\nfab: exit=1";
        let at = |script: &str| {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":format!("bash {script} '{inner}'")}, "error":error});
            selector(p.as_object().unwrap(), true, root)
        };
        assert_eq!(at("/g/.state/hooks/.state/hub-cost/scripts/repl_6bd603cc.sh").as_deref(), Some("test_hint.py::test_hint_fires"));
        // Only the chain's own trap folder unwraps: elsewhere the operand is a script's data, never a command.
        for script in ["/g/.state/hub-cost/scripts/t.sh", "/g/.state/hooks/.state/hub-cost/scripts/x/t.sh", "/tmp/t.sh", "t.sh"] {
            assert_eq!(at(script), None, "{script}");
        }
    }

    #[test]
    fn a_job_log_read_by_its_id_names_any_runner_failure() {
        let cargo = "failures:\n    a::b\n\ntest result: FAILED. 1 passed; 1 failed";
        for (cmd, out, expected) in [
            ("fab tail node-a job_0123456789abcdef01234567 | tail -5", cargo, Some("a::b")),
            ("fab job log job_0123456789abcdef01234567", "---- a::c stdout ----\ntest result: FAILED. 0 passed; 1 failed", Some("a::c")),
            ("grep FAIL /s/results/job_0123456789abcdef01234567/att_1.log", "--- FAIL: TestOne (0.01s)\nFAIL\tpkg/x\t0.1s", Some("pkg/x::TestOne")),
            ("python3 - <<'PY'\nopen('job_0123456789abcdef01234567.log')\nPY", "FAILED t/a.py::test_b - x\n1 failed in 0.1s", Some("t/a.py::test_b")),
            // A passing summary, an id one digit short or long, or one inside a longer word: silent.
            ("fab tail node-a job_0123456789abcdef01234567", "test a ... FAILED\ntest result: ok. 1 passed", None),
            ("fab tail node-a job_0123456789abcdef0123456", cargo, None),
            ("fab tail node-a job_0123456789abcdef012345678", cargo, None),
            ("fab tail node-a xjob_0123456789abcdef01234567", cargo, None),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":0,"stdout":out}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), expected, "{cmd}");
        }
        // The closing list names the test only right under `failures:`, and only for cargo's shapes.
        let p = json!({"tool_name":"Bash", "tool_input":{"command":"go test ./... | tail"}, "tool_response":{"exitCode":0,"stdout":"failures:\n    a::b\nFAIL"}});
        assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")), None);
    }

    #[test]
    fn a_go_failure_is_named_with_its_package() {
        let fab = "--- FAIL: TestSame (0.00s)\nFAIL\nFAIL\texample.com/m/b\t0.003s\nFAIL\n\n[fab.test.failure_debug] example.com/m/b::TestSame\npa debug: stopped at b/x_test.go:9";
        let jid = "fab job log job_0123456789abcdef01234567";
        for (cmd, out, expected) in [
            ("fab test --repo . -- go test ./...", fab, "example.com/m/b::TestSame"),
            (jid, fab, "example.com/m/b::TestSame"),
            // The runner's selector line wins even when a filter dropped the package line.
            ("fab test --repo . -- bash -c 'go test ./... | grep FAIL'", "--- FAIL: TestSame (0.00s)\nFAIL\n[fab.test.failure_debug] example.com/m/b::TestSame", "example.com/m/b::TestSame"),
            // Without that line: the first test, with the first package line after it; a later package never claims it.
            ("go test ./...", "--- FAIL: TestSame (0.00s)\nFAIL\nFAIL\texample.com/m/b\t0.003s\n--- FAIL: TestOther (0.00s)\nFAIL\tother/c\t0.1s", "example.com/m/b::TestSame"),
            ("go test ./...", "    --- FAIL: TestOne/sub (0.01s)\nFAIL\tpkg/x\t0.1s", "pkg/x::TestOne/sub"),
            // No package line, or one that is not a selector: the bare name, as before.
            ("go test ./...", "--- FAIL: TestSame (0.00s)\nFAIL", "TestSame"),
            ("go test ./...", "--- FAIL: TestSame (0.00s)\nFAIL\texample.org/../bad\t0.1s", "TestSame"),
            // Cargo shapes never take a Go package.
            ("cargo test", "test a::b ... FAILED\nFAIL\tpkg/x\t0.1s", "a::b"),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "tool_response":{"exitCode":1,"stdout":out}});
            assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some(expected), "{cmd}\n{out}");
        }
        // An unsafe selector line is never used; the runner's own name stands.
        let p = json!({"tool_name":"Bash", "tool_input":{"command":"cargo test"}, "tool_response":{"exitCode":1,"stdout":"test a ... FAILED\n[fab.test.failure_debug] --help"}});
        assert_eq!(selector(p.as_object().unwrap(), false, Path::new("/nowhere")).as_deref(), Some("a"));
    }

    #[test]
    fn ignores_mentions_and_unsafe_names() {
        for (cmd, name) in [
            ("echo cargo test", "a"),
            ("fab test -- echo cargo test", "a"),
            ("fab test -- bash -c 'echo cargo test'", "a"),
            ("fab test -- bash -c 'cargo test; echo done'", "a"),
            ("fab test -- bash -c 'cargo test | tail'", "a"),
            ("fab test -- bash -c \"$SCRIPT\"", "a"),
            ("fab test -- bash -c 'cargo test' extra", "a"),
            ("fab test -- bash -o pipefail -c 'cargo test'", "a"),
            ("bash -c 'cargo test $(echo x)'", "a"),
            ("bash -c 'bash -c \"bash -c cargo\\ test\"'", "a"),
            ("cargo test", "--help"),
            ("cargo test", "a;id"),
        ] {
            let p = json!({"tool_name":"Bash", "tool_input":{"command":cmd}, "error":format!("test {name} ... FAILED")});
            assert_eq!(selector(p.as_object().unwrap(), true, Path::new("/nowhere")), None);
        }
    }
}
