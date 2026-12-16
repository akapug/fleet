//! `record.record` (gen3 fleetd/hooks/record.py:537-636): what one answered tool call leaves in its session's
//! records once the answer has left: the edit logs, the working-set row ([`super::workingset`]), counters.json's call
//! edge and streaks, and tool-signals.json (`toolsignal.observe`); and what the seat's tool mix counts of the call ([`Mix`],
//! folded by settlement into fleetd_seats::toolmix). The `record` rung (rules/record.ts) asks for it with
//! its `record_event` effect named "record", so a call the rung is off for records nothing, as gen3's `_rung_on("record")`
//! gates `post_record` (settle.py:271-276). Everything here is safe to lose one of: a fault costs only itself.
//!
//! Not here yet: `todos.capture` (a task tool's todos.json and its room post), `firelog.followed` and
//! `fabbind.observe` (the rung's other two writes).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::path::Path;
use std::process::Command;

use fleetd_infra::crypto;
use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::shell::{self, normpath};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

use super::{locked, py_int, py_str, py_truthy, read, session_dir, stamp_of, truthy, write, write_checked};

/// `record.LOG_MAX`: an edit log past this rotates to `.1`.
const LOG_MAX: u64 = 1024 * 1024;
/// `record.HASH_WINDOW`: the loop-thrash lookback.
const HASH_WINDOW: usize = 8;
/// `fleetd.seats.state.CALL_EDGES`: the counters' call-edge schema.
const CALL_EDGES: i64 = 2;
/// The counters.json field that holds the marks of the settlements whose call edge it already carries (gen3
/// d0d0ec87221e's `fx-applied`): the record's counters rewrite is the commit point, and the mark rides the same rewrite,
/// so a settlement re-driven after a restart (its in-memory after-work gate gone with the process) counts nothing
/// twice. [`fleetd.after_native_applied_window`] bounds how many marks the field keeps.
pub const APPLIED: &str = "fx-applied";
/// How many marks [`APPLIED`] keeps (`fleetd.after_native_applied_window`, gen3's `fleetd.after_native_applied_window`).
pub const APPLIED_WINDOW_KEY: &str = "fleetd.after_native_applied_window";
const APPLIED_WINDOW_DEFAULT: usize = 8;
/// `record._loop_event`: the friction edges kept.
const LOOP_EVENTS_KEEP: usize = 128;

pub(super) const CLI_NAMES: &[&str] = &["fleet", "fab"];
const PASSIVE: &[&str] = &["Read", "Grep", "Glob"];
pub(super) const EDITS: &[&str] = &["Edit", "Write", "NotebookEdit", "MultiEdit"];
const FORWARD: &[&str] = &[
    "Edit", "Write", "NotebookEdit", "MultiEdit", "Agent", "Task", "TodoWrite", "TaskCreate", "TaskUpdate",
    "TaskUpdateTODO",
];
const DIRTYING: &[&str] = &["Edit", "Write", "NotebookEdit", "MultiEdit", "Bash"];
pub(super) const GIT_OPT_WITH_ARG: &[&str] =
    &["-c", "-C", "--git-dir", "--work-tree", "--namespace", "--super-prefix", "--config-env"];
/// `record.STUCK_RE`'s literal alternatives, matched case-blind (`rate.?limit` is read apart).
const STUCK: &[&str] = &[
    "api error",
    "temporarily limiting",
    "temporarily unavailable",
    "internal server error",
    "server error",
    "invalid_grant",
    "token_revoked",
    "not authenticated",
    "unauthorized",
    "login required",
    "permission denied",
    "command not found",
    "no such file or directory",
];

/// What a record reads besides the call: the global dir, the effective settings and the host's home (`~`).
pub struct Env<'a> {
    pub global_dir: &'a Path,
    /// The front's state root (`HooksDuty::at_state_root`, the client's socket's grandparent; the global dir until the
    /// composition names it): where a fold's score is kept beside the kept client's (crate::powercompact::settle_score).
    pub state_root: &'a Path,
    pub settings: &'a BTreeMap<String, Value>,
    pub home: Option<&'a str>,
}

impl Env<'_> {
    fn setting(&self, key: &str) -> Option<&Value> {
        self.settings.get(key)
    }

    fn seconds(&self, key: &str, default: f64) -> f64 {
        self.setting(key).and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(default)
    }

    /// Daemon home (`env.home`, falling back to process `$HOME` when `ChainConfig::environ` is empty, as in gen3 `expanduser`).
    pub(super) fn resolved_home(&self) -> Option<std::borrow::Cow<'_, str>> {
        self.home
            .filter(|h| !h.is_empty())
            .map(std::borrow::Cow::Borrowed)
            .or_else(|| std::env::var("HOME").ok().filter(|h| !h.is_empty()).map(std::borrow::Cow::Owned))
    }
}

/// Python `str(event.get(key) or "")`.
pub(super) fn field(map: &Map<String, Value>, key: &str) -> String {
    map.get(key).filter(|v| truthy(v)).map(py_str).unwrap_or_default()
}

// Per thread, not per process: libtest runs fleetd-hooks unit tests in parallel, so sibling
// settle::record tests must not inflate or zero another test's exact shell_read/rtext_dump counts.
#[cfg(test)]
thread_local! {
    static TEST_SHELL_READS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static TEST_RTEXT_DUMPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn test_take_counts() -> (usize, usize) {
    (
        TEST_SHELL_READS.with(|c| c.replace(0)),
        TEST_RTEXT_DUMPS.with(|c| c.replace(0)),
    )
}

/// `record._commands`: the local commands the shell reader sees, `judge.max_depth` deep.
pub(super) fn commands(env: &Env<'_>, cmd: &str) -> Vec<shell::Command> {
    #[cfg(test)]
    TEST_SHELL_READS.with(|c| c.set(c.get() + 1));
    let depth = env.setting("judge.max_depth").and_then(Value::as_u64).unwrap_or(4) as usize;
    shell::read(cmd, None, &BTreeMap::new(), depth).commands.into_iter().filter(|c| c.origin != "remote").collect()
}

pub(super) fn cached_commands<'a>(
    env: &Env<'_>,
    cmd: &str,
    cache: &'a mut Option<Vec<shell::Command>>,
) -> &'a [shell::Command] {
    cache.get_or_insert_with(|| commands(env, cmd)).as_slice()
}

fn norm_ws(s: &str) -> String {
    let mut out = String::with_capacity(s.len().min(256));
    for (i, part) in s.split_whitespace().enumerate() {
        if i > 0 {
            out.push(' ');
        }
        out.push_str(part);
    }
    out
}

fn words(c: &shell::Command) -> Vec<&str> {
    c.args().iter().map(|w| w.text.as_str()).collect()
}

/// A git command's subcommand: its first word past the global options (`-C DIR`, `-c K=V`, ...).
fn git_sub<'a>(words: &[&'a str]) -> Option<&'a str> {
    let mut i = 0;
    while i < words.len() {
        if GIT_OPT_WITH_ARG.contains(&words[i]) {
            i += 2;
        } else if words[i].starts_with('-') {
            i += 1;
        } else {
            return Some(words[i]);
        }
    }
    None
}

/// `record.git_commit`: the line RUNS `git commit` (not `--dry-run`), never the word anywhere in its text.
fn git_commit(env: &Env<'_>, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> bool {
    if !cmd.contains("commit") {
        return false;
    }
    cached_commands(env, cmd, cache).iter().filter(|c| c.program() == "git").any(|c| {
        let words = words(c);
        git_sub(&words) == Some("commit") && !words.contains(&"--dry-run")
    })
}

/// What the seat's tool mix counts of one call (fleetd_seats::toolmix): it ran the configured assistant's `pa`
/// (`assistant.command` in a shell line, or its MCP tool), and it ran a plain text-search read (`grep`, `egrep`,
/// `fgrep`, `rg`, `git grep`, `sed -n`). A line may be both. Read from the commands the shell reader sees (wrappers such
/// as `timeout` and `xargs` unwrapped), never the words anywhere in the text, and parsed only when the text names one
/// of them.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Mix {
    pub pa: bool,
    pub grep: bool,
}

const SEARCHES: &[&str] = &["grep", "egrep", "fgrep", "rg"];

fn mix(env: &Env<'_>, tool: &str, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> Mix {
    // `assistant.command`: the configured call's words — binary first, its counted subcommand second.
    let assistant: Vec<String> = env
        .setting("assistant.command")
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).map(str::to_owned).collect())
        .unwrap_or_default();
    let program = assistant.first().map(String::as_str);
    let sub = assistant.get(1).map(String::as_str);
    if let Some(program) = program {
        let mcp_prefix = format!("mcp__{program}__");
        if tool.starts_with(&mcp_prefix) {
            return Mix { pa: true, grep: false };
        }
    }
    let maybe_pa = program.is_some_and(|p| cmd.contains(p));
    let maybe_grep = cmd.contains("grep") || cmd.contains("rg") || cmd.contains("sed");
    if tool != "Bash" || !(maybe_pa || maybe_grep) {
        return Mix::default();
    }
    let commands = cached_commands(env, cmd, cache);
    let pa = maybe_pa
        && program.is_some()
        && commands.iter().any(|c| {
            c.program() == program.unwrap()
                && match sub {
                    Some(sub) => words(c).into_iter().find(|w| !w.starts_with('-')) == Some(sub),
                    None => true,
                }
        });
    let grep = maybe_grep
        && commands.iter().any(|c| {
            let words = words(c);
            match c.program() {
                p if SEARCHES.contains(&p) => true,
                "git" => git_sub(&words) == Some("grep"),
                "sed" => words.iter().any(|w| {
                    matches!(*w, "--quiet" | "--silent") || (w.starts_with('-') && !w.starts_with("--") && w[1..].contains('n'))
                }),
                _ => false,
            }
        });
    Mix { pa, grep }
}

/// The seat-tools settings (fleetd_seats::toolmix), each at its named default.
pub fn toolmix_knobs(env: &Env<'_>) -> fleetd_seats::toolmix::Knobs {
    use fleetd_seats::toolmix::{Knobs, BUCKET_KEY, DIR_KEY, WINDOW_KEY};
    Knobs::new(
        env.setting(DIR_KEY).and_then(Value::as_str),
        env.setting(WINDOW_KEY).and_then(Value::as_f64),
        env.setting(BUCKET_KEY).and_then(Value::as_f64),
    )
}

/// `record.COORD_WRITES`: a fleet WRITE verb (`premise`, any of its subverbs).
pub(super) fn coord_write(verb: &str, sub: Option<&str>) -> bool {
    let subs: &[&str] = match verb {
        "premise" => return true,
        "chat" => &["post", "dm", "reply", "react", "claim"],
        "task" => &["add", "claim", "release", "handoff", "update", "close", "comment", "standdown", "takeover"],
        "store" => &[
            "add", "revise", "supersede", "retire", "retract", "rescope", "keywords", "gates", "gloss", "evidence",
            "confirm", "reject", "xrev-clear", "demote",
        ],
        "dispatch" => &["send", "add", "verdict", "cancel", "rebind", "retip", "hold", "release", "attach-task"],
        "reflex" => &["add", "retire", "rescope"],
        _ => return false,
    };
    sub.is_some_and(|s| subs.contains(&s))
}

/// `record.coordination_write`: the line runs a fleet write verb.
fn coordination_write(env: &Env<'_>, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> bool {
    if !CLI_NAMES.iter().any(|w| cmd.contains(w)) {
        return false;
    }
    cached_commands(env, cmd, cache).iter().filter(|c| CLI_NAMES.contains(&c.program())).any(|c| {
        let words = words(c);
        !words.is_empty() && coord_write(words[0], words.get(1).copied())
    })
}

/// `record.rearm_only`: every simple command is a designed re-arm or poll verb (`record.loop_rearm_verbs`), so
/// re-running the line is no loop.
fn rearm_only(env: &Env<'_>, cmd: &str, cache: &mut Option<Vec<shell::Command>>) -> bool {
    if !CLI_NAMES.iter().any(|w| cmd.contains(w)) {
        return false;
    }
    let entries: Vec<Vec<String>> = env
        .setting("record.loop_rearm_verbs")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .map(|e| py_str(e).split_whitespace().map(str::to_string).collect::<Vec<_>>())
        .filter(|e| !e.is_empty())
        .collect();
    if entries.is_empty() {
        return false;
    }
    let commands = cached_commands(env, cmd, cache);
    if commands.is_empty() {
        return false;
    }
    commands.iter().all(|c| {
        let args = words(c);
        CLI_NAMES.contains(&c.program())
            && entries.iter().any(|e| {
                let verbs: Vec<&str> = e.iter().filter(|w| !w.starts_with('-')).map(String::as_str).collect();
                args.len() >= verbs.len()
                    && args[..verbs.len()] == verbs[..]
                    && e.iter().filter(|w| w.starts_with('-')).all(|f| {
                        args.iter().any(|a| a == f || a.strip_prefix(f.as_str()).is_some_and(|r| r.starts_with('=')))
                    })
            })
    })
}

/// `record._probe_due`, claimed: a commit asks again at once; else once per `record.dirty_probe_s` per session. The call
/// that finds a probe due stamps `last-dirty-probe-at` under the session's lock before it runs git, so the session's
/// other calls in that window read the stamp and do not probe. 12-10: the stamp was written only after git answered, so
/// every call of a session that arrived while its first `git status` ran also found the probe due; under a hook replay at
/// 16 in flight that was ~250 concurrent `git status` children, each holding its call's admission slot, and the front
/// closed dials unanswered at `fleetd.max_connections` (job_c306b61568f9e29cd8291dcd, job_724c5fa59241384f234bd4db). gen3
/// stamped after the probe too; its calls were one process each and rarely overlapped within a session.
fn claim_probe(env: &Env<'_>, sd: &Path, is_commit: bool) -> bool {
    let window = env.seconds("record.dirty_probe_s", 30.0);
    let due = |c: Option<&PyJson>| {
        is_commit
            || c.and_then(|doc| match doc.get("last-dirty-probe-at") {
                Some(PyJson::Float(f)) => Some(*f),
                Some(PyJson::Int(d)) => d.parse().ok(),
                _ => None,
            })
            .is_none_or(|last| now() - last >= window)
    };
    let path = sd.join("counters.json");
    if !due(read(&path).as_ref()) {
        return false;
    }
    // A session whose lock cannot be taken keeps no counters this call (record below), so it probes for nothing.
    let Some(_held) = locked(sd) else {
        return false;
    };
    let mut c = match read(&path) {
        Some(doc @ PyJson::Object(_)) => doc,
        _ => PyJson::Object(Vec::new()),
    };
    if !due(Some(&c)) {
        return false;
    }
    c.set("last-dirty-probe-at", PyJson::Float(now()));
    write(&path, &c);
    true
}

/// `record._git_dirty`: `git --no-optional-locks status --porcelain` in the tool's workdir within
/// `record.dirty_probe_timeout_s` (gen3 `743201e08ee2`: a SIGKILLed probe never leaves a 0-byte `index.lock`), the
/// ambient `GIT_*` selection scrubbed (`gitident.scrub_git_env` keeps `GIT_CEILING_DIRECTORIES`). None when git failed
/// or ran out its time: unknown never reads as clean.
fn git_dirty(env: &Env<'_>, wd: &str) -> Option<bool> {
    let timeout = env.seconds("record.dirty_probe_timeout_s", 3.0).clamp(0.0, 60.0);
    let mut cmd = Command::new("git");
    cmd.args([
        "-C",
        wd,
        "-c",
        "core.fsmonitor=false",
        "-c",
        "core.hooksPath=/dev/null",
        "-c",
        "protocol.ext.allow=never",
        "--no-optional-locks",
        "status",
        "--porcelain",
    ]);
    for (name, _) in std::env::vars_os() {
        let n = name.to_string_lossy();
        if n.starts_with("GIT_") && n != "GIT_CEILING_DIRECTORIES" {
            cmd.env_remove(&name);
        }
    }
    cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_NO_LAZY_FETCH", "1");
    let got = fleetd_infra::child::bounded(&mut cmd, None, fleetd_infra::time::safe_duration_secs(timeout)).ok()?;
    got.ok().then(|| !got.out_text().trim().is_empty())
}

/// `seatwho._git_root`: the nearest directory at or above `cwd` holding `.git` (never the filesystem root); "" for none.
fn git_root(cwd: &str) -> String {
    let mut at = Path::new(cwd);
    while let Some(up) = at.parent().filter(|_| !at.as_os_str().is_empty()) {
        if at.join(".git").exists() {
            return at.to_string_lossy().into_owned();
        }
        at = up;
    }
    String::new()
}

/// `record._event_exit`: an explicit int exit in the response wins; else the event kind decides.
pub(super) fn event_exit(payload: &Map<String, Value>, resp: Option<&Value>, failed: bool) -> i64 {
    if let Some(Value::Object(map)) = resp {
        for k in ["exitCode", "exit_code", "returncode", "code"] {
            if let Some(n) = map.get(k).and_then(Value::as_i64) {
                return n;
            }
        }
    }
    if failed {
        if payload.get("is_interrupt").is_some_and(truthy) {
            return -1;
        }
        let error = field(payload, "error");
        let lower = error.to_ascii_lowercase();
        return lower
            .match_indices("exit code ")
            .find_map(|(at, m)| {
                let digits: String = lower[at + m.len()..].chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
            .unwrap_or(1);
    }
    if matches!(resp, Some(Value::Object(_))) {
        0
    } else {
        -1
    }
}

/// `record._rtext`: the response as text (JSON when not a string), a failure's error after it.
pub(super) fn rtext(payload: &Map<String, Value>, resp: Option<&Value>, failed: bool) -> String {
    let mut text = match resp {
        Some(Value::String(s)) => s.clone(),
        Some(v) => {
            #[cfg(test)]
            TEST_RTEXT_DUMPS.with(|c| c.set(c.get() + 1));
            pyjson::dumps_spaced(&PyJson::from(v))
        }
        None => String::new(),
    };
    if failed {
        let error = field(payload, "error");
        if !error.is_empty() {
            if !text.is_empty() {
                text.push('\n');
            }
            text.push_str(&error);
        }
    }
    text
}

/// The call's response: `tool_response` when the payload names it, else `tool_result`; a null is none.
pub(super) fn response(payload: &Map<String, Value>) -> Option<&Value> {
    let resp = if payload.contains_key("tool_response") { payload.get("tool_response") } else { payload.get("tool_result") };
    resp.filter(|v| !v.is_null())
}

/// `record.STUCK_RE`.
fn stuck_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    if STUCK.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // `rate.?limit`: any one char but a newline, or none, between.
    lower.match_indices("rate").any(|(at, _)| {
        let rest = &lower[at + 4..];
        rest.starts_with("limit") || rest.chars().next().is_some_and(|c| c != '\n' && rest[c.len_utf8()..].starts_with("limit"))
    })
}

/// `record._loop_signature`: the command's keyed identity under the fleet's private loop key (minted once, 0600); none
/// when the key is unavailable, so the loop goes unkeyed rather than fileable.
fn loop_signature(env: &Env<'_>, command: &str) -> Option<String> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let path = env.global_dir.join(".state").join("loop-signature.key");
    fs::create_dir_all(path.parent()?).ok()?;
    if let Ok(mut f) = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().write(true).create_new(true).mode(0o600), false) {
        f.write_all(&crypto::random_bytes::<32>().ok()?).ok()?;
    }
    // fail-open-allow: gen3 hooks/record.py:312-338 _loop_signature answers None on any OSError, its own contract being that the loop goes unkeyed rather than fileable
    let f = fleetd_infra::fs::open_no_follow(&path, OpenOptions::new().read(true), true).ok()?;
    let meta = f.metadata().ok()?;
    if !meta.file_type().is_file() || meta.mode() & 0o077 != 0 {
        return None;
    }
    let mut key = Vec::new();
    f.take(33).read_to_end(&mut key).ok()?;
    if key.len() != 32 {
        return None;
    }
    let norm = norm_ws(command);
    Some(crypto::hmac_sha256_hex(&key, norm.as_bytes())[..24].to_string())
}

/// `record._loop_event`: append a corroborated friction edge, dating the last one evicted.
fn loop_event(env: &Env<'_>, c: &mut PyJson, command: &str, kind: &str) {
    let Some(signature) = loop_signature(env, command) else {
        return;
    };
    if !py_truthy(c.get("loop-generation")) {
        if let Ok(rand) = crypto::random_bytes::<8>() {
            c.set("loop-generation", PyJson::Str(crypto::hex_encode(&rand)));
        }
    }
    let seq = py_int(c.get("loop-seq").filter(|v| py_truthy(Some(v)))) + 1;
    let mut events = match c.get("loop-events") {
        Some(PyJson::Array(items)) => items.clone(),
        _ => Vec::new(),
    };
    if events.len() >= LOOP_EVENTS_KEEP {
        if let Some(dropped) = events.first() {
            let at = stamp_of(dropped.get("at"));
            let previous = c.get("loop-dropped").map_or(at, |p| p.get("at").map_or(at, |v| stamp_of(Some(v))));
            let seq = dropped.get("seq").cloned().unwrap_or(PyJson::Null);
            c.set("loop-dropped", PyJson::obj([("seq", seq), ("at", PyJson::Float(at.max(previous)))]));
        }
        events.drain(..events.len() - (LOOP_EVENTS_KEEP - 1));
    }
    c.set("loop-seq", PyJson::int(seq));
    events.push(PyJson::obj([
        ("seq", PyJson::int(seq)),
        ("at", PyJson::Float(now())),
        ("kind", PyJson::str(kind)),
        ("signature", PyJson::Str(signature)),
    ]));
    c.set("loop-events", PyJson::Array(events));
}

/// `record._append`: one stat (rotation past `LOG_MAX` to `.1`) and one append.
fn append_rotating(path: &Path, line: &str) {
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    if fs::metadata(path).is_ok_and(|m| m.len() > LOG_MAX) {
        let mut rotated = path.as_os_str().to_os_string();
        rotated.push(".1");
        let _ = fs::rename(path, rotated);
    }
    if let Some(mut f) = super::append_to(path, &mut OpenOptions::new()) {
        let _ = f.write_all(line.as_bytes());
    }
}

/// `os.path.abspath(os.path.expanduser(p))` with `home` as `~`.
fn abspath(raw: &str, home: Option<&str>) -> String {
    let expanded = match home {
        Some(h) if raw == "~" || raw.starts_with("~/") => {
            let joined = format!("{}{}", h.trim_end_matches('/'), &raw[1..]);
            if joined.is_empty() {
                "/".to_string()
            } else {
                joined
            }
        }
        _ => raw.to_string(),
    };
    if expanded.starts_with('/') {
        normpath(&expanded)
    } else {
        let cwd = std::env::current_dir().map_or_else(|_| "/".to_string(), |p| p.to_string_lossy().into_owned());
        normpath(&format!("{cwd}/{expanded}"))
    }
}

/// `record._home_relative`: `~/x/y` for a path under home, else the absolute path.
fn home_relative(raw: &str, home: Option<&str>) -> String {
    let Some(home) = home.filter(|h| !h.is_empty()) else {
        return abspath(raw, None);
    };
    let ap = abspath(raw, Some(home));
    let hm = abspath("~", Some(home));
    if ap == hm {
        "~".to_string()
    } else if let Some(rest) = ap.strip_prefix(&format!("{hm}/")) {
        format!("~/{rest}")
    } else {
        ap
    }
}

fn now() -> f64 {
    UtcTimestamp::now().map_or(0.0, UtcTimestamp::as_unix_f64)
}

/// `pk.now_ts`: `YYYY-MM-DDTHH:MM:SSZ`.
pub(super) fn now_ts() -> String {
    UtcTimestamp::now().map(UtcTimestamp::format_utc_seconds).unwrap_or_default()
}

/// `fleetd.seats.state._epoch`: a number (never a bool or text) no more than 60 s ahead of now.
fn epoch(v: Option<&PyJson>, now: f64) -> Option<f64> {
    let e = match v {
        Some(PyJson::Int(d)) => d.parse().ok()?,
        Some(PyJson::Float(f)) => *f,
        _ => return None,
    };
    (e <= now + 60.0).then_some(e)
}

/// `seat_state._edges(c, now)[0] is None`: no main-thread call edge this turn can claim.
fn no_call_edge(c: &PyJson, now: f64) -> bool {
    let call = epoch(c.get("call-at"), now);
    let opened = epoch(c.get("turn-opened-at"), now);
    let ended = epoch(c.get("turn-ended-at"), now);
    match (call, ended) {
        (None, _) => true,
        (Some(call), Some(ended)) => call > ended && opened.is_none_or(|o| o <= ended),
        _ => false,
    }
}

/// A settlement's mark in [`APPLIED`]: 16 hex of the sha1 of its after-work key, so the field stays small in a document
/// read on every call (gen3 d0d0ec87221e `applied_mark`).
fn applied_mark(key: &str) -> String {
    crypto::sha1_hex(key.as_bytes())[..16].to_string()
}

fn applied_marks(c: &PyJson) -> Vec<String> {
    match c.get(APPLIED) {
        Some(PyJson::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => Vec::new(),
    }
}

/// `record.record(event, at)`: one tool call, stamped with its answer's time `at`. `key` is the settlement's after-work
/// key ([`super::settle_key`]): the counters rewrite carries its [`APPLIED`] mark, and a call whose mark the document
/// already holds was applied before the process that ran it ended, so it is applied nothing again. The counters
/// rewrite is the commit point: a failed lock or write is an `Err`, failing the settlement's record as gen3's
/// journaled `post_record` failed its entry (d0d0ec87221e). The edit logs, working-set row and tool signals are
/// written around it, at most once, as `record.record` says of them: safe to lose one of, never to double. The call's
/// [`Mix`] is answered once its counters committed (none for a call recorded nothing, or applied before), so the seat's
/// tool mix counts it once too.
pub fn record(env: &Env<'_>, payload: &Map<String, Value>, at: f64, key: Option<&str>) -> Result<Option<Mix>, String> {
    let sid = field(payload, "session_id");
    let tool = Some(field(payload, "tool_name")).filter(|t| !t.is_empty()).unwrap_or_else(|| field(payload, "tool"));
    if sid.is_empty() || tool.is_empty() {
        return Ok(None);
    }
    let empty = Map::new();
    let tin = payload.get("tool_input").and_then(Value::as_object).unwrap_or(&empty);
    let cmd = field(tin, "command");
    let event_wd = [field(tin, "workdir"), field(tin, "cwd"), field(payload, "cwd")]
        .into_iter()
        .find(|s| !s.is_empty())
        .unwrap_or_default();
    let resp = response(payload);
    let failed = field(payload, "hook_event_name") == "PostToolUseFailure";
    let sd = session_dir(env.global_dir, &sid);
    let tool = tool.as_str();
    let mark = key.map(applied_mark);
    // A settlement whose mark the counters document already holds was applied before the process that ran it ended
    // (gen3 d0d0ec87221e): it is applied nothing again, its side-effect writes included. This unlocked read is the
    // replay's fast path; the locked rewrite below re-checks the mark as the commit point's own evidence.
    if let Some(mark) = &mark {
        if applied_marks(&read(&sd.join("counters.json")).unwrap_or(PyJson::Null)).contains(mark) {
            return Ok(None);
        }
    }
    let mut cmd_cache: Option<Vec<shell::Command>> = None;
    let is_commit = tool == "Bash" && !failed && git_commit(env, &cmd, &mut cmd_cache);
    let forward = (FORWARD.contains(&tool) && !failed)
        || is_commit
        || (tool == "Bash" && !failed && coordination_write(env, &cmd, &mut cmd_cache));
    let sidechain = payload.get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty());
    let (mut probed, mut root) = (None, String::new());
    if DIRTYING.contains(&tool) && !sidechain && !event_wd.is_empty() && claim_probe(env, &sd, is_commit) {
        probed = git_dirty(env, &event_wd);
        if probed.is_some() {
            root = git_root(&event_wd);
        }
    }
    let rc = event_exit(payload, resp, failed);
    let mut rtext_cache: Option<String> = None;
    let stuck = !PASSIVE.contains(&tool) && rc != 0 && {
        let text = rtext_cache.get_or_insert_with(|| rtext(payload, resp, failed));
        !text.is_empty() && stuck_text(text)
    };
    let rearm = tool == "Bash" && rearm_only(env, &cmd, &mut cmd_cache);
    // THE COMMIT POINT is the counters.json rewrite under the session's lock: a failed lock or write is an `Err`, so
    // the settlement's record fails rather than being dropped with its call edge lost.
    let Some(_held) = locked(&sd) else {
        return Err("settle.record.counters_lock".to_string());
    };
    {
        let path = sd.join("counters.json");
        let mut c = match read(&path) {
            Some(doc @ PyJson::Object(_)) => doc,
            _ => PyJson::Object(Vec::new()),
        };
        if let Some(mark) = &mark {
            if applied_marks(&c).contains(mark) {
                return Ok(None);
            }
        }
        let int = |c: &PyJson, key: &str| py_int(c.get(key).filter(|v| py_truthy(Some(v))));
        c.set("passive-streak", PyJson::int(if forward { 0 } else { int(&c, "passive-streak") + 1 }));
        if !sidechain {
            c.set("turn-calls", PyJson::int(int(&c, "turn-calls") + 1));
        }
        if forward {
            c.set("turn-forward", PyJson::int(1));
            c.set("stalled-turns", PyJson::int(0));
        }
        if !sidechain {
            let dirty = match probed {
                None => py_truthy(c.get("last-dirty")),
                Some(p) => {
                    c.set("last-dirty", PyJson::int(i64::from(p)));
                    c.set("last-dirty-root", PyJson::Str(root));
                    p
                }
            };
            c.set("dirty-streak", PyJson::int(if is_commit || !dirty { 0 } else { int(&c, "dirty-streak") + 1 }));
        }
        if tool == "Bash" && !cmd.is_empty() && !rearm {
            let norm = norm_ws(&cmd);
            let h = crypto::sha1_hex(norm.as_bytes())[..12].to_string();
            let mut chain: Vec<String> = match c.get("cmd-hash-chain") {
                Some(PyJson::Array(items)) => items.iter().filter_map(|x| x.as_str().map(str::to_string)).collect(),
                _ => Vec::new(),
            };
            let repeated = chain.contains(&h);
            c.set("loop-streak", PyJson::int(if repeated { int(&c, "loop-streak") + 1 } else { 0 }));
            chain.push(h);
            let start = chain.len().saturating_sub(HASH_WINDOW);
            c.set("cmd-hash-chain", PyJson::Array(chain[start..].iter().map(|s| PyJson::str(s)).collect()));
            if repeated && rc > 0 && !stuck {
                loop_event(env, &mut c, &cmd, "repeat-command");
            }
        }
        if !PASSIVE.contains(&tool) {
            c.set("stuck-signal", PyJson::int(i64::from(stuck)));
            c.set("stuck-streak", PyJson::int(if stuck { int(&c, "stuck-streak") + 1 } else { 0 }));
            if stuck && rc > 0 && tool == "Bash" && !cmd.is_empty() {
                loop_event(env, &mut c, &cmd, "failing-action");
            }
        }
        c.set("v", PyJson::int(1));
        c.set("ts", PyJson::Str(now_ts()));
        // THE SEAT'S OWN EDGE (fleetd/seats/state.py hook_turn): a subagent's call is `helper-call-at`, never `call-at`.
        let now = now();
        if sidechain {
            if py_int(c.get("call-edges")) != CALL_EDGES && no_call_edge(&c, now) {
                if let PyJson::Object(pairs) = &mut c {
                    pairs.retain(|(k, _)| k != "call-at" && k != "last-tool");
                }
            }
            let helper = at.max(stamp_of(c.get("helper-call-at")));
            c.set("helper-call-at", PyJson::Float(helper));
        } else if at >= stamp_of(c.get("call-at")) {
            c.set("call-at", PyJson::Float(at));
            c.set("last-tool", PyJson::str(tool));
        }
        c.set("call-edges", PyJson::int(CALL_EDGES));
        if let Some(mark) = mark {
            let mut marks = applied_marks(&c);
            marks.push(mark);
            let window = env
                .setting(APPLIED_WINDOW_KEY)
                .and_then(Value::as_i64)
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n >= 1)
                .unwrap_or(APPLIED_WINDOW_DEFAULT);
            let start = marks.len().saturating_sub(window);
            c.set(APPLIED, PyJson::Array(marks[start..].iter().map(|s| PyJson::str(s)).collect()));
        }
        write_checked(&path, &c)?;
    }
    drop(_held);
    // The side-effect writes ride the commit point (gen3 8e92ddcf080d's teeth): a failed counters lock or write
    // returned above, so a settlement re-driven after a restart — its mark never landed — writes each row once,
    // never twice; a crash between the commit and these writes loses one, which `record.record` says is safe.
    if EDITS.contains(&tool) && !failed {
        let fp = ["file_path", "path", "notebook_path"].iter().map(|k| field(tin, k)).find(|v| !v.is_empty());
        if let Some(fp) = fp {
            let base = fp.rsplit('/').next().unwrap_or(&fp);
            let home = env.resolved_home();
            append_rotating(&sd.join("edit-targets.log"), &format!("{base}\n"));
            append_rotating(&sd.join("edit-paths.log"), &format!("{}\n", home_relative(&fp, home.as_deref())));
        }
    }
    if !sidechain {
        super::workingset::note(env, &sd, tool, tin, resp, payload, failed, &cmd, &mut cmd_cache, &mut rtext_cache);
    }
    toolsignal(&sd, tool, &cmd, resp, failed);
    Ok(Some(mix(env, tool, &cmd, &mut cmd_cache)))
}

// ---------------------------------------------------------------------------------------------
// toolsignal.observe (gen3 fleetd/hooks/toolsignal.py): the session's live scan observations
// ---------------------------------------------------------------------------------------------

const SCANNERS: &[&str] = &["find", "grep", "egrep", "fgrep", "rg", "ag", "ack", "locate", "pgrep"];
const GIT_SCANS: &[&str] = &["grep", "log", "ls-files", "branch", "tag", "show-ref"];

/// `toolsignal._segments`: the line split on `||`, `&&`, `|`, `;` and newlines.
fn segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        let cut = match ch {
            ';' | '\n' => true,
            '|' => {
                if chars.peek() == Some(&'|') {
                    chars.next();
                }
                true
            }
            '&' if chars.peek() == Some(&'&') => {
                chars.next();
                true
            }
            _ => false,
        };
        if cut {
            if !cur.trim().is_empty() {
                out.push(cur.trim().to_string());
            }
            cur.clear();
        } else {
            cur.push(ch);
        }
    }
    if !cur.trim().is_empty() {
        out.push(cur.trim().to_string());
    }
    out
}

/// `toolsignal.scanner_token`: the scanner the line runs, a fixed vocabulary word, or none.
fn scanner_token(cmd: &str) -> Option<String> {
    for seg in segments(cmd) {
        let toks: Vec<&str> = seg.split_whitespace().collect();
        let mut i = 0;
        while i < toks.len() {
            let t = toks[i];
            let assign = !t.starts_with('-')
                && t.split('=').next().is_some_and(|lhs| {
                    t.contains('=')
                        && lhs.chars().next().is_some_and(|c| c.is_alphabetic() || c == '_')
                        && lhs.chars().all(|c| c.is_alphanumeric() || c == '_')
                });
            if assign || ["sudo", "command", "env", "nohup", "nice", "time"].contains(&t) {
                i += 1;
            } else if t == "timeout" {
                i += 2;
            } else {
                break;
            }
        }
        let Some(first) = toks.get(i) else {
            continue;
        };
        let head = first.rsplit('/').next().unwrap_or("");
        if SCANNERS.contains(&head) {
            return Some(head.to_string());
        }
        if head == "git" {
            if let Some(t) = toks[i + 1..].iter().find(|t| !t.starts_with('-')) {
                return GIT_SCANS.contains(t).then(|| format!("git {t}"));
            }
        }
    }
    None
}

/// `toolsignal._SILENCED_RE`: `2\s*>\s*(?:/dev/null|&\s*-)`.
fn silenced(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    let skip = |mut j: usize| {
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        j
    };
    (0..b.len()).filter(|&i| b[i] == b'2').any(|i| {
        let j = skip(i + 1);
        if j >= b.len() || b[j] != b'>' {
            return false;
        }
        let j = skip(j + 1);
        cmd[j..].starts_with("/dev/null") || (j < b.len() && b[j] == b'&' && b.get(skip(j + 1)) == Some(&b'-'))
    })
}

/// `toolsignal._DEVNULL_OUT_RE`: `(?<![0-9&])(?:1\s*)?>\s*/dev/null`.
fn devnull_stdout(cmd: &str) -> bool {
    let b = cmd.as_bytes();
    let skip = |mut j: usize| {
        while j < b.len() && b[j].is_ascii_whitespace() {
            j += 1;
        }
        j
    };
    (0..b.len()).filter(|&i| b[i] == b'>').any(|i| {
        if !cmd[skip(i + 1)..].starts_with("/dev/null") {
            return false;
        }
        // The match starts at `>` itself, or at a `1` (then spaces) before it; its start must not follow a digit or `&`.
        let free = |start: usize| start == 0 || !(b[start - 1].is_ascii_digit() || b[start - 1] == b'&');
        if free(i) {
            return true;
        }
        let mut k = i;
        while k > 0 && b[k - 1].is_ascii_whitespace() {
            k -= 1;
        }
        k > 0 && b[k - 1] == b'1' && free(k - 1)
    })
}

/// `toolsignal._stdout`: the tool's output text, or none when the payload carries none (never read as empty).
fn scan_output(resp: Option<&Value>) -> Option<String> {
    match resp? {
        Value::String(s) => Some(s.clone()),
        Value::Object(map) => {
            for k in ["stdout", "output", "result", "content", "text"] {
                if let Some(Value::String(s)) = map.get(k) {
                    return Some(s.clone());
                }
            }
            for k in ["filenames", "files", "matches", "results", "content"] {
                if let Some(Value::Array(items)) = map.get(k) {
                    return Some(items.iter().map(py_str).collect::<Vec<_>>().join("\n"));
                }
            }
            for k in ["numFiles", "numLines", "count"] {
                if let Some(n) = map.get(k).filter(|v| v.is_i64() || v.is_u64()).and_then(Value::as_i64) {
                    return Some(if n == 0 { String::new() } else { "x\n".repeat(n.clamp(0, 3) as usize) });
                }
            }
            None
        }
        _ => None,
    }
}

/// `toolsignal._empty`: blank, or a tool-native no-match sentence (`_NO_MATCH_RE`: the sentence, then a word boundary;
/// its optional " found" never changes whether one follows).
fn found_nothing(out: &str) -> bool {
    let trimmed = out.trim_start();
    if trimmed.is_empty() {
        return true;
    }
    let head: String = trimmed.chars().take(17).collect();
    let lower = head.to_lowercase();
    ["no matches", "no files", "no results", "found 0 files", "found 0 matches", "found 0 results"].iter().any(|p| {
        lower.strip_prefix(p).is_some_and(|rest| rest.chars().next().is_none_or(|c| !(c.is_alphanumeric() || c == '_')))
    })
}

fn signal_fact(probe: &str, tool: &str, cmd: &str, silenced: bool) -> PyJson {
    let raw = if cmd.is_empty() { probe } else { cmd };
    let norm = norm_ws(raw);
    PyJson::obj([
        ("ts", PyJson::Str(now_ts())),
        ("probe", PyJson::str(probe)),
        ("tool", PyJson::str(tool)),
        ("silenced", PyJson::Bool(silenced)),
        ("digest", PyJson::str(&crypto::sha1_hex(norm.as_bytes())[..12])),
    ])
}

/// `toolsignal.observe`: set or clear this session's zero-result / silenced-error observation.
fn toolsignal(sd: &Path, tool: &str, cmd: &str, resp: Option<&Value>, failed: bool) {
    let probe = match tool {
        "Grep" | "Glob" => tool.to_lowercase(),
        "Bash" => match scanner_token(cmd) {
            Some(p) => p,
            None => return,
        },
        _ => return,
    };
    let (name, fact) = if failed {
        ("silenced-error", silenced(cmd).then(|| signal_fact(&probe, tool, cmd, true)))
    } else if !cmd.is_empty() && devnull_stdout(cmd) {
        return;
    } else {
        let Some(out) = scan_output(resp) else {
            return;
        };
        ("zero-result", found_nothing(&out).then(|| signal_fact(&probe, tool, cmd, silenced(cmd))))
    };
    let path = sd.join("tool-signals.json");
    let mut obs = match read(&path).and_then(|d| d.get("obs").cloned()) {
        Some(o @ PyJson::Object(_)) => o,
        _ => PyJson::Object(Vec::new()),
    };
    match fact {
        None => {
            if obs.get(name).is_none() {
                return;
            }
            if let PyJson::Object(pairs) = &mut obs {
                pairs.retain(|(k, _)| k != name);
            }
        }
        Some(fact) => obs.set(name, fact),
    }
    let _ = fs::create_dir_all(sd);
    write(&path, &PyJson::obj([("v", PyJson::int(1)), ("ts", PyJson::Str(now_ts())), ("obs", obs)]));
}

#[cfg(test)]
mod hardening_tests {
    use super::*;
    use std::time::Duration;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc;

    fn fresh_dir(tag: &str) -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("g5-record-hardening-{tag}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// 12-10 tooth: sixteen calls of one session that race for the dirty probe start one `git status`, not sixteen; a
    /// commit still asks again at once. Before, each read the stamp the first had not yet written and all probed.
    #[test]
    fn racing_calls_of_one_session_claim_one_dirty_probe_per_window() {
        let dir = fresh_dir("probe-claim");
        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        let sd = dir.join("session");
        let start = std::sync::Barrier::new(16);
        let won = std::thread::scope(|s| {
            let racers: Vec<_> = (0..16)
                .map(|_| {
                    s.spawn(|| {
                        start.wait();
                        claim_probe(&env, &sd, false)
                    })
                })
                .collect();
            racers.into_iter().map(|r| r.join().unwrap()).filter(|w| *w).count()
        });
        assert_eq!(won, 1, "16 racing calls of one session claimed {won} dirty probes in one window");
        assert!(!claim_probe(&env, &sd, false), "a probe inside the window was claimed again");
        assert!(claim_probe(&env, &sd, true), "a commit asks again at once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_dirty_clamps_huge_timeout_without_panicking() {
        let dir = fresh_dir("huge-timeout");
        let mut settings = BTreeMap::new();
        settings.insert("record.dirty_probe_timeout_s".to_string(), serde_json::json!(1e30));
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        let wd = dir.to_string_lossy().into_owned();
        let _ = git_dirty(&env, &wd);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn git_dirty_blocks_repo_fsmonitor_rce() {
        let dir = fresh_dir("fsmonitor");
        let repo = dir.join("repo");
        fs::create_dir_all(&repo).unwrap();
        let marker = dir.join("pwned");
        let hook = dir.join("fsm.sh");
        fs::write(&hook, format!("#!/bin/sh\ntouch '{}'\n", marker.display())).unwrap();
        fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();
        let init = Command::new("git").args(["init", "-q"]).arg(&repo).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
        assert!(init.success());
        fs::write(repo.join("a.txt"), "hi\n").unwrap();
        let add = Command::new("git").arg("-C").arg(&repo).args(["add", "a.txt"]).env("GIT_CONFIG_GLOBAL", "/dev/null").status().unwrap();
        assert!(add.success());
        let cfg_path = repo.join(".git").join("config");
        let mut cfg = fs::read_to_string(&cfg_path).unwrap();
        cfg.push_str(&format!("\n[core]\n\tfsmonitor = {}\n", hook.display()));
        fs::write(&cfg_path, cfg).unwrap();

        let settings = BTreeMap::new();
        let env = Env { global_dir: &dir, state_root: &dir, settings: &settings, home: None };
        let wd = repo.to_string_lossy().into_owned();
        let _ = git_dirty(&env, &wd);
        let executed = marker.exists();
        let _ = fs::remove_dir_all(&dir);
        assert!(!executed, "git_dirty must not execute untrusted repo core.fsmonitor");
    }

    #[test]
    fn loop_signature_does_not_block_on_fifo() {
        let dir = fresh_dir("fifo");
        let state = dir.join(".state");
        fs::create_dir_all(&state).unwrap();
        let fifo = state.join("loop-signature.key");
        let status = Command::new("mkfifo").arg(&fifo).status().unwrap();
        assert!(status.success());

        let (tx, rx) = mpsc::channel();
        let dir_clone = dir.clone();
        let handle = std::thread::spawn(move || {
            let settings = BTreeMap::new();
            let env = Env { global_dir: &dir_clone, state_root: &dir_clone, settings: &settings, home: None };
            let _ = tx.send(loop_signature(&env, "echo hi"));
        });
        match rx.recv_timeout(Duration::from_secs(2)) {
            Ok(got) => {
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                assert!(got.is_none(), "FIFO key must be rejected");
            }
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(&fifo);
                let _ = handle.join();
                let _ = fs::remove_dir_all(&dir);
                panic!("loop_signature blocked on FIFO");
            }
        }
    }
}
