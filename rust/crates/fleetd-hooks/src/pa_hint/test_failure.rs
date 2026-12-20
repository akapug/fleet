//! Only a named failure from the runner that was actually invoked can supply a debug selector.
use std::path::Path;

use fleetd_infra::shell;
use serde_json::{Map, Value};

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

/// Advice only. The answer adapter decides whether the note reaches this harness.
pub(crate) fn note(
    config: &crate::chains::ChainConfig,
    assistant: &[String],
    payload: &Map<String, Value>,
    failure_event: bool,
    pending: &crate::settle::prompt::PendingHints,
) -> Option<(String, crate::settle::prompt::HintReservation)> {
    if assistant.is_empty()
        || !config
            .settings
            .get("assistant.test_failure_hint")
            .or_else(|| crate::facts::catalog_default("assistant.test_failure_hint"))?
            .as_bool()?
    {
        return None;
    }
    let test = selector(payload, failure_event, &config.state_root)?;
    if assistant
        .iter()
        .any(|word| word.is_empty() || !word.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./+-".contains(&b)))
    {
        return None;
    }
    let home = config.environ.get("HOME").map(String::as_str);
    let dir = crate::settle::inject_seen_dir(&config.global_dir, &config.settings, home);
    let hold = pending.reserve(&dir, payload, &test)?;
    Some((format!("see why: {} debug --test {test}", assistant.join(" ")), hold))
}

/// `trap_root`: the hook chain's state root, whose hub-cost trap wrapper hides the seat's command (crate::hubcost).
pub(crate) fn selector(payload: &Map<String, Value>, failure_event: bool, trap_root: &Path) -> Option<String> {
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
    let (runner, own_exit) = runner(command, trap_root)?;
    // The runner's own exit decides when the command returns it; a success is never overridden.
    if own_exit && exit == 0 {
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
    let texts: Vec<&str> = fields.into_iter().filter_map(Value::as_str).collect();
    // A hidden exit counts as failed only on the runner's own failure summary, never on a name line alone.
    if !(own_exit && exit > 0) && !texts.iter().flat_map(|t| window(t)).any(|line| runner.failed(line)) {
        return None;
    }
    texts.iter().find_map(|t| window(t).find_map(|line| runner.name(line))).map(str::to_owned)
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
}

// The runner and whether the command's exit is that runner's own. `None` when no recognised runner is called. The trap
// wrapper's `eval "$1"` returns the wrapped command's exit, so the wrapped command is read in its place.
fn runner(command: &str, trap_root: &Path) -> Option<(Runner, bool)> {
    match crate::hubcost::trap_payload(trap_root, command) {
        Some(wrapped) => runner_in(&wrapped, MAX_SCRIPT_NESTING),
        None => runner_in(command, MAX_SCRIPT_NESTING),
    }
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
            // `1 failed, 2 passed in 0.12s`, with or without the `=` rule around it.
            Self::Pytest => {
                let mut count = false;
                line.split(|c: char| c.is_whitespace() || c == ',').filter(|w| !w.is_empty()).any(|w| {
                    let hit = count && w == "failed";
                    count = w.bytes().all(|b| b.is_ascii_digit());
                    hit
                })
            }
        }
    }

    fn name(self, line: &str) -> Option<&str> {
        let name = if matches!(self, Self::Cargo | Self::Workspace) && line.starts_with("test ") {
            line.strip_prefix("test ")?.strip_suffix(" ... FAILED")?
        } else if matches!(self, Self::Go | Self::Workspace) {
            let rest = line.strip_prefix("--- FAIL: ")?;
            rest.split_once(" (").map_or(rest, |(name, _)| name)
        } else if matches!(self, Self::Pytest) {
            let rest = line.strip_prefix("FAILED ")?;
            let node = rest.split_once(" - ").map_or(rest, |(node, _)| node);
            node.split_once(".py::").filter(|(_, test)| !test.is_empty())?;
            node
        } else {
            return None;
        };
        // One literal shell word, never an option, glob, traversal or fragment of a quoted name.
        (name.len() <= MAX_SELECTOR_BYTES
            && name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
            && !name.contains("..")
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_:/.-".contains(&b)))
        .then_some(name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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
            ("bash -c 'go test ./... | tail'", "--- FAIL: TestOne (0.01s)\nFAIL\tpkg/x\t0.1s", "TestOne"),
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
