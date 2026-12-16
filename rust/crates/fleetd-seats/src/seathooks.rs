//! Seat prompt-hook installation, agy's shared hooks file, OpenCode's plugin, and Devin MCP bearer-file rendering.
//!
//! Ensures every launched seat carries a prompt hook (`UserPromptSubmit`) fail-closed before pane
//! placement (`gap-prompt-lanes-every-harness`), and renders `<devin config home>/mcp_config.json`
//! stdio `--header-file` entries for `seats.devin_mcp_servers` without ever placing a bearer in
//! argv or env (`gen3-hotfix-f8ec7db57a7e`).

use std::fs;
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use fleetd_infra::fs::{configwrite, read_no_follow, replace_atomic, ReplaceOptions};
use fleetd_infra::json;
use fleetd_infra::peer::effective_uid;
use fleetd_infra::regex::python;
use serde_json::{json, Map, Value};

use crate::recipe::{family_of, Family};

/// Setting naming a Devin seat's bearer-file MCP servers (`<server>=<https url>` words).
pub const DEVIN_MCP_KEY: &str = "seats.devin_mcp_servers";
const CONFIG_MAX_BYTES: u64 = 16 << 20;
/// The first words of fleet's Claude hook line (gen3 scripts/move_seat.py apply_move); a command in this form is fleet's own.
const MARK: &str = ": fleet move_seat front-seats;";

fn read_json_object(path: &Path) -> Result<Option<Map<String, Value>>, String> {
    let (bytes, cut) = match read_no_follow(path, CONFIG_MAX_BYTES, false) {
        Ok(got) => got,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    if cut { return Err("exceeds 16 MiB size cap".to_owned()); }
    let val: Value = json::decode(&bytes).map_err(|e| format!("invalid JSON: {e}"))?;
    val.as_object().cloned().ok_or_else(|| "root must be a JSON object".to_owned()).map(Some)
}

fn write_json_object(path: &Path, doc: Map<String, Value>, trailing_nl: bool) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let mut bytes = serde_json::to_vec_pretty(&Value::Object(doc)).map_err(|e| format!("encode JSON: {e}"))?;
    if trailing_nl { bytes.push(b'\n'); }
    replace_atomic(path, &bytes, ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

fn trimmed<'a>(record: &'a Map<String, Value>, key: &str) -> Option<&'a str> {
    record.get(key).and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty())
}

/// Verify the seat's family declares a prompt hook home; refuse by name if hookless.
pub fn require_prompt_hook(seat: &str, record: &Map<String, Value>) -> Result<&'static Family, String> {
    let family = family_of(record);
    let label = family.map(|f| f.name).or_else(|| trimmed(record, "family")).or_else(|| trimmed(record, "harness")).unwrap_or("unknown");
    match family {
        Some(f) if f.hooks.is_some() => Ok(f),
        _ => Err(format!("{seat} (family {label}) has no prompt hook (UserPromptSubmit): no hook home is declared in the seat catalog")),
    }
}

/// Ensure a seat's prompt hook file and (for Devin) its MCP header-file config are ready before launch.
pub fn ensure_for_seat(seat: &str, record: &Map<String, Value>, settings: &Map<String, Value>) -> Result<(), String> {
    let family = require_prompt_hook(seat, record)?;
    let hook_home = family.hooks.unwrap_or("unknown");
    if hook_home == AGY_HOOK_HOME {
        // agy reads the host's one hooks file (`seats.vendor_cli_hooks_file` agy=), never a file under the seat's
        // config_home: the stub this branch used to write into `<config_home>/hooks.json` was a file agy never opens.
        let fail = |why: String| format!("{seat} (family {}, hook home {hook_home}): {why}", family.name);
        let path = settings.get(AGY_FILE_KEY).and_then(Value::as_str).filter(|s| !s.is_empty())
            .ok_or_else(|| fail(format!("{AGY_FILE_KEY} has no agy= word: agy's hooks file is unnamed")))?;
        return ensure_agy(Path::new(path), settings).map(|_| ()).map_err(fail);
    }
    let hook_file = match hook_home {
        "claude-settings" => trimmed(record, "config_home").map(|d| Path::new(d).join("settings.json")),
        "devin-config" => trimmed(record, "config_file").map(PathBuf::from).or_else(|| trimmed(record, "config_home").map(|d| Path::new(d).join("config.json"))),
        "cursor-hooks" => trimmed(record, "hooks_file").map(PathBuf::from).or_else(|| trimmed(record, "config_home").map(|d| Path::new(d).join("hooks.json"))),
        _ => None,
    };
    if let Some(path) = hook_file {
        ensure_hook_file(seat, family, hook_home, &path, settings)?;
    }
    if hook_home == "devin-config" {
        let dir = trimmed(record, "config_home").map(PathBuf::from)
            .or_else(|| trimmed(record, "config_file").and_then(|p| Path::new(p).parent().map(Path::to_path_buf)));
        if let Some(config_dir) = dir {
            ensure_devin_mcp(&config_dir, settings)?;
        }
    }
    Ok(())
}

/// The three settings a claude-settings home's hook line names, each as a resolved path (`ensure_hook_file`): the release
/// door's artifact root (its `front-seats/<seat>` pins), the gen5 estate (its `live` client) and the hook socket.
pub const ARTIFACT_ROOT_KEY: &str = "seats.artifact_root";
pub const ESTATE_ROOT_KEY: &str = "release.gen5_follow.estate_root";
pub const HOOK_SOCK_KEY: &str = "release.gen5_follow.hook_sock";
pub const HOOK_PATH_KEYS: [&str; 3] = [ARTIFACT_ROOT_KEY, ESTATE_ROOT_KEY, HOOK_SOCK_KEY];
/// How long the hook line's client waits for fleetd's socket to come back across a front restart
/// (`FLEET_HOOK_RESTART_WAIT_MS`, go/client/cmd/fleet/main.go restartWaitEnv), read as the launch reads the paths.
pub const RESTART_WAIT_KEY: &str = "fleetd.hook_restart_wait_ms";
/// The client's `--hello` in ms, which the line passes, and twice of which (connect, then hello) a call spends
/// before its patience starts, so a patience is held under the harness's timeout by that much.
const HELLO_MS: u64 = 2000;
/// What every client call in a hook line starts with. The client caps its own processors at one (go/internal/procs), but
/// only after the Go runtime has started, which by then has woken a thread for each idle processor; a cap in the
/// environment is there before the runtime. The client starts no program on a hook call that could inherit it.
const CLIENT_ENV: &str = "GOMAXPROCS=1";

/// Seed the whole key, never individual fields: even a partial operator value is authoritative.
/// The catalog stores JSON objects as text; accept an already decoded object in a settings map too.
pub(crate) fn seed_claude_attribution(doc: &mut Map<String, Value>, settings: &Map<String, Value>) -> Result<bool, String> {
    const KEY: &str = "seats.claude_attribution";
    if doc.contains_key("attribution") {
        return Ok(false);
    }
    let value = match settings.get(KEY).or_else(|| crate::duty::shipped_defaults().get(KEY)) {
        Some(Value::String(text)) => json::decode(text.as_bytes()).map_err(|_| format!("{KEY} must be a JSON object"))?,
        Some(value) => value.clone(),
        None => return Err(format!("{KEY} unset")),
    };
    if !value.is_object() || value.get("commit").is_some_and(|v| !v.is_string())
        || value.get("pr").is_some_and(|v| !v.is_string()) || value.get("sessionUrl").is_some_and(|v| !v.is_boolean()) {
        return Err(format!("{KEY} must be an object with string commit/pr and boolean sessionUrl when present"));
    }
    doc.insert("attribution".to_owned(), value);
    Ok(true)
}

fn ensure_hook_file(seat: &str, family: &Family, hook_home: &str, path: &Path, settings: &Map<String, Value>) -> Result<(), String> {
    let fail = |why: String| format!("{seat} (family {}, hook home {hook_home}): cannot install UserPromptSubmit hook in {}: {why}", family.name, path.display());
    let found = read_json_object(path).map_err(fail)?;
    let existed = found.is_some();
    let mut doc = found.unwrap_or_default();
    let hooks_obj = doc.entry("hooks".to_string()).or_insert_with(|| Value::Object(Map::new()))
        .as_object_mut().ok_or_else(|| fail("hooks field is not an object".into()))?;
    let shape = match hook_home {
        "claude-settings" => Shape::Claude,
        "devin-config" => Shape::Devin,
        _ => {
            // Every other hook home keeps its one prompt hook as it was: Claude's event set below is Claude's.
            if !hooks_obj.contains_key("UserPromptSubmit") {
                hooks_obj.insert("UserPromptSubmit".to_string(), json!([{"hooks": [{"type": "command", "command": "fleet hook UserPromptSubmit"}]}]));
            }
            return write_json_object(path, doc, false).map_err(fail);
        }
    };
    let before = hooks_obj.clone();
    fleet_rows(hooks_obj, settings, shape).map_err(fail)?;
    let hooks_current = existed && *hooks_obj == before;
    // Grok, Cursor and Pi also load Claude hooks, but do not run the Claude harness.
    // A bad seats.claude_attribution skips the seed, never the hook install (see home.rs render_for_launch).
    let seeded = matches!(family.harness, crate::recipe::CLAUDE_NATIVE | crate::recipe::CLAUDE_PROXY)
        && seed_claude_attribution(&mut doc, settings).unwrap_or(false);
    if hooks_current && !seeded {
        return Ok(());
    }
    write_json_object(path, doc, false).map_err(fail)
}

/// Which CLI's file a hook row set is rendered for: Claude Code's settings.json, or a Devin seat's `--config` file, whose
/// `hooks` object is Claude-shaped and whose every command names its event `devin:<Event>` so the intake reads Devin's
/// payload in its own shape (gen3 fleetd/seathooks.py `ensure_devin`/`devin_groups`, 32ac9dff25; go/client cursor.go).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shape { Claude, Devin }

/// The word a Devin row's command names its event with (gen3 fleetd/hooks/devin.py PREFIX).
const DEVIN_PREFIX: &str = "devin:";
/// The events Devin fires that fleetd serves (gen3 fleetd/hooks/devin.py EVENTS; go/client/internal/sock/native.go).
const DEVIN_EVENTS: [&str; 9] =
    ["SessionStart", "UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop", "SubagentStop", "PreCompact", "PostCompact", "SessionEnd"];
/// Devin's tool, as its payload names it -> the name the rules read it under (gen3 devin.py TOOLS): `exec` only when its
/// input carries a command, `grep` and `glob` whatever it holds, so hub-cost judges their root (346794e0229f). The adapter
/// (fleetd-hooks adapters.rs) and the PreToolUse matcher ([`with_vendor_names`]) read this one table, and [`GROK_TOOLS`] for
/// Grok: a tool the adapter knows and the matcher does not name is a call fleet is never asked about.
/// (`write`, `edit` and `read` joined 12-16: a live seat's `write` made judge.json, and no row fired for it.
/// `write_to_process` types to the program an `exec` left running, and a shell started there runs the text as its next line;
/// `run_subagent` starts a helper and is left out: the spawn rules ask a brief for lines these seats are not taught, and as shipped,
/// with a stack layer broken, they refuse every one of 128 real briefs, 12-13 to 12-16.) `mcp_call_tool` is another server's
/// tool, as Claude's `mcp__*` tools are: no rule is bound to one, and no row asks.
pub const DEVIN_TOOLS: &[(&str, &str)] = &[
    ("exec", "Bash"), ("grep", "Grep"), ("glob", "Glob"),
    ("write", "Write"), ("edit", "Edit"), ("apply_patch", "Edit"), ("notebook_edit", "NotebookEdit"), ("read", "Read"),
    ("write_to_process", "Bash"),
];
/// Cursor's tools that write a file or run a line, as its hooks name them (2026.12.10-bbb5732, 9816.index.js): its model's
/// `StrReplace` and `Write` both come as `Write`. Cursor runs Claude's own settings file and puts its names for Claude's in the
/// matcher itself (`Bash` -> `Shell`, `Edit` -> `Write`), but Claude has no `Delete`: [`GROK_TOOLS`] holds these names too, and
/// with them the Claude row fires for each.
pub const CURSOR_TOOLS: &[(&str, &str)] = &[("Shell", "Bash"), ("Write", "Write"), ("Delete", "Write")];
/// Grok's tool -> the name the rules read it under: xai-org/grok-build at 2bdd1d6a6369, crates/codegen,
/// xai-grok-tools/src/types/claude_alias.rs, and the id each tool has before xai-grok-agent/src/config.rs renames it.
/// `Shell`, `Write`, `StrReplace` and `Delete` are a toolset whose source is not public (xai-grok-tools/src/bridge.rs and
/// tool_taxonomy.rs name them). Grok runs Claude's own settings file, so a Claude row's matcher names these.
pub const GROK_TOOLS: &[(&str, &str)] = &[
    ("run_terminal_command", "Bash"), ("run_terminal_cmd", "Bash"), ("bash", "Bash"), ("Shell", "Bash"), ("monitor", "Monitor"),
    ("write", "Write"), ("Delete", "Write"),
    ("search_replace", "Edit"), ("edit", "Edit"), ("StrReplace", "Edit"), ("hashline_edit", "Edit"), ("apply_patch", "Edit"),
    ("read_file", "Read"), ("hashline_read", "Read"), ("read", "Read"),
    ("grep", "Grep"), ("hashline_grep", "Grep"), ("grep_files", "Grep"), ("glob", "Glob"),
    ("spawn_subagent", "Agent"), ("task", "Agent"),
    ("kill_command_or_subagent", "TaskStop"), ("kill_terminal_command", "TaskStop"), ("kill_task", "TaskStop"),
    ("skill", "Skill"), ("todo_write", "TodoWrite"), ("todowrite", "TodoWrite"),
];
/// OpenCode's tool -> the name the rules read it under (2.4.4, the tools of its own request to a model; a model that says
/// `bash` or `apply_patch` is heard). Its plugin ([`opencode_plugin`]) asks about every call, so no matcher reads this table.
/// `subagent` starts a helper and is left out: the spawn rules ask a brief for lines only a Claude seat's guide teaches.
pub const OPENCODE_TOOLS: &[(&str, &str)] = &[
    ("shell", "Bash"), ("bash", "Bash"), ("write", "Write"), ("edit", "Edit"), ("patch", "Edit"), ("apply_patch", "Edit"),
    ("read", "Read"), ("grep", "Grep"), ("glob", "Glob"),
];
/// false stamps Devin's per-hook `show_output` false, hiding its `Ran hook:` transcript lines (gen3 devin_groups).
pub const DEVIN_SHOW_OUTPUT_KEY: &str = "seats.devin_hook_show_output";

/// The rows fleet renders, as `EVENT MATCHER TIMEOUT_S` words (`-` for no matcher), for every CLI: Claude's settings, a Devin
/// config and agy's named hook ([`AGY_EVENTS`]).
pub const EVENTS_KEY: &str = "seathooks.events";
/// How long fleetd holds each event's body, as `EVENT=seconds` words: the client's patience, where the row's timeout allows it.
const POLICY_SECONDS_KEY: &str = "fleetd.hook_policy_seconds";

/// One event fleet answers: the tools it fires for, the harness's timeout, and the client's patience (its --timeout and
/// FLEET_HOOK_PATIENCE_MS), which with the connect and the hello stays under that timeout.
struct HookEvent {
    event: String,
    matcher: Option<String>,
    timeout_s: u64,
    patience_ms: u64,
}

/// The events [`EVENTS_KEY`] lists and fleetd answers (gen3 seathooks.py `wanted` and `patience`). A word that does not read,
/// or a matcher that does not compile, is refused by name; an event with no patience left past the hello is left out.
fn hook_events(settings: &Map<String, Value>) -> Result<Vec<HookEvent>, String> {
    let shipped = crate::duty::shipped_defaults();
    let words = |value: Option<&Value>| -> Vec<String> {
        value.and_then(Value::as_array).into_iter().flatten().filter_map(|w| w.as_str().map(str::to_owned)).collect()
    };
    let budgets = [words(settings.get(POLICY_SECONDS_KEY)), words(shipped.get(POLICY_SECONDS_KEY))].concat();
    let mut out = Vec::new();
    for word in words(settings.get(EVENTS_KEY).or_else(|| shipped.get(EVENTS_KEY))) {
        let bad = || format!("{EVENTS_KEY} row {word:?} is not `EVENT MATCHER TIMEOUT_S`");
        let [event, matcher, timeout] = word.split_whitespace().collect::<Vec<_>>()[..] else { return Err(bad()) };
        let timeout_s: u64 = timeout.parse().map_err(|_| bad())?;
        let matcher = (matcher != "-").then(|| matcher.to_owned());
        if let Some(pattern) = matcher.as_deref().filter(|m| *m != "*") {
            python(pattern).map_err(|why| format!("{EVENTS_KEY} row {word:?}: {why}"))?;
        }
        let budget = budgets.iter().filter_map(|row| row.split_once('='))
            .find_map(|(name, seconds)| (name.trim() == event).then(|| seconds.trim().parse::<f64>().ok()).flatten());
        let Some(budget) = budget.and_then(|s| Duration::try_from_secs_f64(s).ok()) else { continue };
        let budget_ms = u64::try_from(budget.as_millis()).unwrap_or(u64::MAX);
        let patience_ms = budget_ms.min(timeout_s.saturating_mul(1000).saturating_sub(2 * HELLO_MS));
        if patience_ms > HELLO_MS {
            out.push(HookEvent { event: event.to_owned(), matcher, timeout_s, patience_ms });
        }
    }
    Ok(out)
}

/// `matcher`, which names Claude's tools, also naming each of a CLI's own whose rules name it fires for and which it does not
/// fire for itself (gen3 seathooks.py `devin_groups`). Each name is anchored, so no other tool that holds it fires.
fn with_vendor_names(matcher: &str, tools: &[(&str, &str)]) -> Result<String, String> {
    if matcher == "*" {
        return Ok(matcher.to_owned());
    }
    let fires = python(matcher)?;
    Ok(tools.iter().filter(|(spoken, rules)| fires.is_match(rules) && !fires.is_match(spoken))
        .fold(matcher.to_owned(), |out, (spoken, _)| format!("{out}|^{spoken}$")))
}

/// The paths and restart wait every fleet hook line names, read once from the launch's resolved settings
/// ([`HOOK_PATH_KEYS`], [`RESTART_WAIT_KEY`]): the seat's pin under `<artifact root>/front-seats` when that link exists, else
/// the gen5 estate's `live` client, on the hook socket. Each CLI's line is this one client call in that CLI's own wrapper.
struct HookLine {
    pins: Option<String>,
    live: String,
    sock: String,
    wait: u64,
}

impl HookLine {
    fn read(settings: &Map<String, Value>) -> Result<HookLine, String> {
        let path_of = |key: &str| settings.get(key).and_then(Value::as_str).map(|s| s.trim_end_matches('/').to_owned()).filter(|s| !s.is_empty());
        let (Some(estate), Some(sock)) = (path_of(ESTATE_ROOT_KEY), path_of(HOOK_SOCK_KEY)) else {
            return Err(format!("{ESTATE_ROOT_KEY} and {HOOK_SOCK_KEY} must resolve to paths"));
        };
        let wait = settings.get(RESTART_WAIT_KEY).and_then(Value::as_u64)
            .ok_or_else(|| format!("{RESTART_WAIT_KEY} must resolve to a whole number of milliseconds"))?;
        // An empty artifact root (the setting's own "adds nothing") has no pins to follow: the line runs the live client.
        let pins = path_of(ARTIFACT_ROOT_KEY).map(|artifacts| format!("{artifacts}/front-seats"));
        Ok(HookLine { pins, live: format!("{estate}/live/bin/fleetc"), sock, wait })
    }

    /// A Claude settings (or Devin config) row's command, and OpenCode's plugin's: the pinned client when the seat has a pin,
    /// else the live one. `named`: the event, for a CLI whose payload fleet reads by it. Only exit 2 refuses: a client
    /// that got no answer ends with another status, and the call runs.
    fn claude(&self, patience_ms: u64, named: Option<&str>) -> String {
        let named = named.map(|event| format!(" --event {event}")).unwrap_or_default();
        let client = |bin: &str| format!(
            "{CLIENT_ENV} FLEET_HOOK_RESTART_WAIT_MS={} FLEET_HOOK_PATIENCE_MS={patience_ms} exec {bin} hook{named} --sock {} --timeout {patience_ms} --hello {HELLO_MS}",
            self.wait, self.sock
        );
        let pinned = self.pins.as_deref().map(|front_seats| format!(
            "case \"${{FLEET_CHAT_NAME-}}\" in \"\"|*/*|.|..) ;; *) if [ -L {front_seats}/\"$FLEET_CHAT_NAME\" ]; then {}; fi ;; esac; ",
            client(&format!("{front_seats}/\"$FLEET_CHAT_NAME\"/bin/fleetc"))
        )).unwrap_or_default();
        format!("{MARK} {pinned}{}", client(&self.live))
    }

    /// agy's command for `event` (gen3 seathooks.py `agy_command`): a caller with no FLEET_CHAT_NAME (an agy session no
    /// seat runs) gets agy's neutral answer at once with no fleetd call; the command moves to its agy process's own folder
    /// (agy runs a hook in the hooks file's folder); a miss (the client's exit 1) prints the neutral answer and exits 0, since
    /// agy reads any nonzero exit, and `{}` on PreToolUse, as a DENY (measured 2026-11-22); a hold's refusal (exit 2) stands.
    fn agy(&self, patience_ms: u64, event: &str) -> String {
        let neutral = agy_neutral(event);
        let pick = match self.pins.as_deref() {
            Some(front_seats) => format!(
                "if [ -L {front_seats}/\"$FLEET_CHAT_NAME\" ]; then c={front_seats}/\"$FLEET_CHAT_NAME\"/bin/fleetc; else c={}; fi; ",
                self.live
            ),
            None => format!("c={}; ", self.live),
        };
        format!(
            "{AGY_MARK} case \"${{FLEET_CHAT_NAME-}}\" in \"\"|*/*|.|..) printf \"%s\\n\" '{neutral}'; exit 0 ;; esac; \
             cd -P \"/proc/$PPID/cwd\" 2>/dev/null; {pick}\
             {CLIENT_ENV} FLEET_HOOK_RESTART_WAIT_MS={} FLEET_HOOK_PATIENCE_MS={patience_ms} \"$c\" hook --event {AGY_PREFIX}{event} --sock {} --timeout {patience_ms} --hello {HELLO_MS}; \
             rc=$?; if [ \"$rc\" = 1 ]; then printf \"%s\\n\" '{neutral}'; exit 0; fi; exit \"$rc\"",
            self.wait, self.sock
        )
    }
}

// -- agy: the host's one hooks file -----------------------------------------------------------------------------------
//
// agy runs named hooks from `~/.gemini/config/hooks.json` (and a workspace's `.agents/hooks.json`), never settings.json
// (gen3 fleetd/hooks/agy.py; journal 2026-11-22-agy-hooks). The file is the host's, shared by every agy session and by
// Orca's `orca-status` hook, and each seat's HOME (`agy-homes/<acct>`) links its `.gemini/config` to it. Fleet owns one
// named hook in it, AGY_NAME; every other named hook keeps its place and bytes. Ported from gen3 seathooks.py
// `agy_hooks`/`ensure_agy` (32ac9dff25, 11-22), which gen5 dropped at the cutover: the 12-13 00:48 file was bridged by hand.

/// The family catalog's hook home for agy (crate::recipe FAMILIES).
const AGY_HOOK_HOME: &str = "gemini-hooks";
/// The named hook fleet owns in agy's hooks file (gen3 AGY_NAME).
pub const AGY_NAME: &str = "fleet";
/// The first words of fleet's agy command (gen3 AGY_MARK).
const AGY_MARK: &str = ": fleet agy-hook;";
/// The word an agy command names its event with (gen3 fleetd/hooks/agy.py PREFIX; go/client cursor.go).
const AGY_PREFIX: &str = "agy:";
/// `<cli>=<file>` words naming a vendor CLI's shared hooks file; the launch's settings carry agy's resolved, `~` the fleet
/// home's user (gen3 `configwrite.expand_path(where, user)`).
pub const AGY_FILE_KEY: &str = "seats.vendor_cli_hooks_file";
/// Where the config writer keeps the displaced bytes of a shared file it rewrites (gen3 `backups_dir`), resolved like
/// [`AGY_FILE_KEY`].
pub const BACKUPS_KEY: &str = "owner_web.config_backups_dir";
/// agy's event -> (the fleet event whose budget and harness timeout it takes, whether agy wants a matcher group).
const AGY_EVENTS: [(&str, &str, bool); 5] = [
    ("SessionStart", "SessionStart", false),
    ("PreToolUse", "PreToolUse", true),
    ("PostToolUse", "PostToolUse", true),
    ("PreInvocation", "PreToolUse", false),
    ("Stop", "Stop", false),
];
/// gen3's two rereads when another writer (Orca) gets in between the read and the write.
const AGY_ATTEMPTS: usize = 2;

/// The answer that changes nothing for an agy event (gen3 agy.py NEUTRAL, `json.dumps` spelled): `{}` on PreToolUse is a deny.
fn agy_neutral(event: &str) -> &'static str {
    match event {
        "PreToolUse" => r#"{"decision": "ask"}"#,
        "Stop" => r#"{"decision": ""}"#,
        _ => "{}",
    }
}

/// The named hook fleet owns, as this release renders it: {agy event: its handlers} (gen3 `agy_hooks`). An event whose
/// harness timeout leaves no patience past the hello is left out.
pub fn agy_hooks(settings: &Map<String, Value>) -> Result<Map<String, Value>, String> {
    let line = HookLine::read(settings)?;
    let mut out = Map::new();
    let events = hook_events(settings)?;
    for (name, fleet, grouped) in AGY_EVENTS {
        let Some(row) = events.iter().find(|row| row.event == fleet) else { continue };
        let handler = json!({"type": "command", "command": line.agy(row.patience_ms, name), "timeout": row.timeout_s});
        out.insert(name.to_owned(), if grouped { json!([{"matcher": "*", "hooks": [handler]}]) } else { json!([handler]) });
    }
    Ok(out)
}

/// Make agy's hooks file hold fleet's named hook as this release renders it, every other named hook as it was (gen3
/// `ensure_agy`), through the config writer: the revision read must still stand at the write, the displaced bytes are
/// backed up, and a conflict rereads. -> true when it wrote.
pub fn ensure_agy(path: &Path, settings: &Map<String, Value>) -> Result<bool, String> {
    let named = Value::Object(agy_hooks(settings)?);
    let backups = settings.get(BACKUPS_KEY).and_then(Value::as_str).filter(|s| !s.is_empty())
        .ok_or_else(|| format!("{BACKUPS_KEY} must resolve to a path"))?;
    // A fresh host or estate fixture has no ~/.gemini/config yet; create only when absent so a symlinked parent still
    // trips configwrite::open_parent (O_NOFOLLOW).
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        if matches!(fs::symlink_metadata(parent), Err(e) if e.kind() == ErrorKind::NotFound) {
            fs::create_dir_all(parent).map_err(|e| format!("{} parent could not be made: {e}", path.display()))?;
        }
    }
    for _attempt in 0..AGY_ATTEMPTS {
        let got = configwrite::read(path).map_err(|e| format!("{} will not read: {}", path.display(), e.message))?;
        let mut doc = if got.exists {
            match serde_json::from_str::<Value>(&got.content) {
                Ok(Value::Object(doc)) => doc,
                Ok(_) => return Err(format!("{} is not a JSON object", path.display())),
                Err(e) => return Err(format!("{} is not JSON ({e})", path.display())),
            }
        } else {
            Map::new()
        };
        if got.exists && doc.get(AGY_NAME) == Some(&named) {
            return Ok(false);
        }
        doc.insert(AGY_NAME.to_owned(), named.clone());
        let text = serde_json::to_string_pretty(&Value::Object(doc)).map_err(|e| format!("encode JSON: {e}"))?;
        match configwrite::write(path, &format!("{text}\n"), &got.revision, "json", Path::new(backups)) {
            Ok(_) => return Ok(true),
            Err(e) if e.is_conflict() => continue,
            Err(e) => return Err(format!("{}: its hooks could not be written: {}", path.display(), e.message)),
        }
    }
    Err(format!("{} changed under each of {AGY_ATTEMPTS} writes; its hooks were left as they are", path.display()))
}

/// The release's pass over agy's hooks file at each green flip: a file that already holds fleet's named hook is rendered
/// again (a hand bridge, or a line an older release wrote, converges); a file with none, or no file, is not given one: a
/// seat's start installs it. -> one line for the flip's report.
pub fn converge_agy(settings: &Map<String, Value>) -> String {
    let Some(path) = settings.get(AGY_FILE_KEY).and_then(Value::as_str).filter(|s| !s.is_empty()).map(Path::new) else {
        return format!("unnamed ({AGY_FILE_KEY} has no agy= word)");
    };
    match read_json_object(path) {
        Ok(Some(doc)) if doc.contains_key(AGY_NAME) => match ensure_agy(path, settings) {
            Ok(true) => format!("{} rendered", path.display()),
            Ok(false) => format!("{} current", path.display()),
            Err(why) => format!("refused ({why})"),
        },
        Ok(_) => format!("{} holds no fleet hook (no agy seat has started on it)", path.display()),
        Err(why) => format!("refused ({}: {why})", path.display()),
    }
}

// -- OpenCode: a plugin in the seat's own config folder ---------------------------------------------------------------
//
// OpenCode 2 runs no hook command, so gen3 called it hookless (harnesses.py) and wrote it no hook: until 12-16 no rule was asked
// about any of its calls. Its plugins may hold a tool call, so fleet's plugin asks the hook line every other CLI's rows run.
// It fires on no prompt: the seat is still woken through its pane, and its family still names no prompt hook home.

/// Fleet's plugin, in the config folder the seat's launch line gives OpenCode ([`crate::vendor_trust::opencode_config_dir`]).
pub const OPENCODE_PLUGIN: &str = "plugin/fleet.js";
/// The event its line names, by which the intake reads OpenCode's payload (fleetd-hooks adapters.rs; go/client cursor.go).
const OPENCODE_EVENT: &str = "opencode:PreToolUse";

/// The plugin as this release renders it: the hook line and the timeout of the PreToolUse row, then its fixed body.
fn opencode_plugin(settings: &Map<String, Value>) -> Result<String, String> {
    let row = hook_events(settings)?.into_iter().find(|row| row.event == "PreToolUse").ok_or_else(|| format!("{EVENTS_KEY} has no PreToolUse row"))?;
    let line = Value::from(HookLine::read(settings)?.claude(row.patience_ms, Some(OPENCODE_EVENT)));
    Ok(format!("// Fleet writes this file at each start of the seat and at each release.\nconst LINE = {line};\nconst LIMIT_S = {};\n\n{}", row.timeout_s, include_str!("opencode_plugin.js")))
}

/// Make `config`, a real folder, hold the plugin as it is rendered now. -> true when it wrote.
fn write_opencode(config: &Path, plugin: &str) -> Result<bool, String> {
    let path = config.join(OPENCODE_PLUGIN);
    let dir = path.parent().unwrap_or(config);
    crate::home::create_private_dir(dir).map_err(|e| e.to_string())?;
    if fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))? != dir {
        return Err(format!("{} leads out of the seat's own folder", dir.display()));
    }
    match read_no_follow(&path, CONFIG_MAX_BYTES, false) {
        Ok((had, _)) if had == plugin.as_bytes() => return Ok(false),
        Ok(_) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(format!("{}: {e}", path.display())),
    }
    replace_atomic(&path, plugin.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(true)
}

/// Give an OpenCode seat about to start its plugin; nothing for any other seat.
pub(crate) fn ensure_opencode(record: &Map<String, Value>, seats_root: &Path, settings: &Map<String, Value>) -> Result<(), String> {
    if crate::vendor_trust::vendor_cli(record).as_deref() != Some("opencode") {
        return Ok(());
    }
    let config = crate::vendor_trust::opencode_config_dir(record, seats_root).map_err(|e| e.to_string())?;
    write_opencode(&config, &opencode_plugin(settings)?).map(|_| ())
}

/// The release's pass over the seats' plugins at each green flip: one that is there is rendered again, and a seat with none is
/// given none, since its start installs it (as [`converge_agy`]). OpenCode watches the file and loads a changed one. -> counts
/// for the flip's report, and each seat whose plugin was left as it is.
pub(crate) fn converge_opencode(seats_root: &Path, settings: &Map<String, Value>) -> String {
    let plugin = opencode_plugin(settings);
    let (mut current, mut written, mut left) = (0, 0, Vec::new());
    let root = fs::canonicalize(seats_root).unwrap_or_else(|_| seats_root.to_path_buf());
    for seat in fs::read_dir(&root).into_iter().flatten().flatten() {
        let config = seat.path().join("opencode/config");
        if fs::symlink_metadata(config.join(OPENCODE_PLUGIN)).is_err() {
            continue;
        }
        match plugin.as_deref().map_err(String::clone).and_then(|plugin| write_opencode(&config, plugin)) {
            Ok(true) => written += 1,
            Ok(false) => current += 1,
            Err(why) => left.push(format!("{}: {why}", seat.file_name().to_string_lossy())),
        }
    }
    let left = if left.is_empty() { String::new() } else { format!(" ({})", left.join("; ")) };
    format!("{current} current, {written} written{left}")
}

/// Whether a hook entry is a command fleet rendered (gen3 `is_fleet`), which the render replaces.
/// Fleet's client opens the command — its mark, or env assignments and `exec` leading a `/bin/fleetc hook`
/// invocation — so a stranger's own hook that only mentions the client mid-command keeps its bytes
/// (meta 12-16: a hook that is not ours must never be deleted for containing our words).
fn is_fleet(hook: &Value) -> bool {
    hook.get("command").and_then(Value::as_str).is_some_and(is_fleet_command)
}

/// gen3 `is_fleet`'s command test, anchored at the command's start.
fn is_fleet_command(command: &str) -> bool {
    command.starts_with(MARK)
        || python(r"^(?:[A-Za-z_][A-Za-z0-9_]*=\S+ )*(?:exec )?\S*/bin/fleetc'?\s+hook(?:\s|$)")
            .is_ok_and(|rx| rx.is_match(command))
}

/// One `hooks` object with every command fleet ever rendered dropped and one fleet row per event fleet answers, where that
/// event's first fleet command stood, else last (gen3 seathooks.py `groups_for` and `render`). Every other hook keeps its
/// place, its matcher and its bytes. The launch and the release both write their rows here.
/// WHY the whole row: from 12-12 gen5 rendered only a row's command again and kept the matcher it found, so a tool the
/// setting gained later never fired in a home that had a row already (12-16: 71 of 109 homes had no `Read`, 105 no `Grep`).
/// WHY Devin is here (12-13, family-culture-parity G7): gen5 kept only a stub prompt hook for a Devin config, so the rows
/// gen3 rendered stayed on gen3's `front/bin/fleetc` path, reaching gen5 only through the 12-12 front symlink.
fn fleet_rows(hooks_obj: &mut Map<String, Value>, settings: &Map<String, Value>, shape: Shape) -> Result<(), String> {
    place_rows(hooks_obj, wanted_rows(settings, shape)?);
    Ok(())
}

/// The row fleet wants for each event fleetd answers, in one CLI's shape.
fn wanted_rows(settings: &Map<String, Value>, shape: Shape) -> Result<Map<String, Value>, String> {
    let line = HookLine::read(settings)?;
    let hide_output = shape == Shape::Devin && settings.get(DEVIN_SHOW_OUTPUT_KEY) == Some(&Value::Bool(false));
    let mut rows = Map::new();
    for HookEvent { event, matcher, timeout_s, patience_ms } in hook_events(settings)? {
        if shape == Shape::Devin && !DEVIN_EVENTS.contains(&event.as_str()) {
            continue;
        }
        let mut row = Map::new();
        if let Some(matcher) = matcher {
            let tools = match shape { Shape::Claude => GROK_TOOLS, Shape::Devin => DEVIN_TOOLS };
            row.insert("matcher".to_owned(), json!(with_vendor_names(&matcher, tools)?));
        }
        let named = (shape == Shape::Devin).then(|| format!("{DEVIN_PREFIX}{event}"));
        let mut hook = json!({"type": "command", "command": line.claude(patience_ms, named.as_deref()), "timeout": timeout_s});
        if hide_output {
            hook["show_output"] = Value::Bool(false);
        }
        row.insert("hooks".to_owned(), json!([hook]));
        rows.insert(event, Value::Object(row));
    }
    Ok(rows)
}

fn place_rows(hooks_obj: &mut Map<String, Value>, mut rows: Map<String, Value>) {
    for (event, groups) in hooks_obj.iter_mut().filter_map(|(event, groups)| Some((event, groups.as_array_mut()?))) {
        for mut group in std::mem::take(groups) {
            let Some(members) = group.get_mut("hooks").and_then(Value::as_array_mut) else {
                groups.push(group);
                continue;
            };
            let before = members.len();
            members.retain(|hook| !is_fleet(hook));
            let (kept, fleets) = (members.len(), before - members.len());
            if fleets > 0 {
                groups.extend(rows.remove(event));
            }
            if kept > 0 || fleets == 0 {
                groups.push(group);
            }
        }
    }
    for (event, row) in rows {
        // Beside the event's other rows (Orca's); a value that is no list is replaced.
        match hooks_obj.get_mut(&event).and_then(Value::as_array_mut) {
            Some(groups) => groups.push(row),
            None => { hooks_obj.insert(event, json!([row])); }
        }
    }
    hooks_obj.retain(|_, groups| groups.as_array().is_none_or(|g| !g.is_empty()));
}

/// What fleet would write now into each kind of hook file, worked out once: [`fleet_rows`]' rows for a Claude settings file
/// and for a Devin config, [`agy_hooks`] for agy's file, and OpenCode's plugin. The seats page compares a seat's file with it.
/// WHY (12-16): the page's hooks badge was green as soon as one command named fleet's client, so 71 of 109 homes whose rows
/// never asked fleet about `Read` read green for four days. The rows here come from the functions that write the files, so
/// the page says a file is current only when the writer would leave it as it is.
#[derive(Debug, Clone)]
pub struct HookRows {
    claude: Result<Map<String, Value>, String>,
    devin: Result<Map<String, Value>, String>,
    agy: Result<Map<String, Value>, String>,
    opencode: Result<String, String>,
}

impl HookRows {
    pub fn read(settings: &Map<String, Value>) -> Self {
        Self { claude: wanted_rows(settings, Shape::Claude), devin: wanted_rows(settings, Shape::Devin), agy: agy_hooks(settings), opencode: opencode_plugin(settings) }
    }

    /// An OpenCode seat's [`OPENCODE_PLUGIN`], whole, or why fleet cannot render it.
    pub fn opencode(&self) -> Result<&str, &str> {
        self.opencode.as_deref().map_err(String::as_str)
    }

    /// The rows of the estate whose global dir this is, by the settings its writers read (a kept read of the settings file).
    pub fn of_estate(global_dir: &Path) -> Self {
        Self::read(&crate::duty::hook_settings(global_dir))
    }

    /// `doc`, a whole hook file of the kind `hook_home` names ([`crate::recipe::HOOK_HOMES`]), as the writer would leave it.
    /// None for a kind fleet writes no rows into.
    pub fn written(&self, hook_home: &str, doc: &Map<String, Value>) -> Option<Result<Map<String, Value>, String>> {
        let rows = match hook_home {
            "claude-settings" => &self.claude,
            "devin-config" => &self.devin,
            AGY_HOOK_HOME => &self.agy,
            _ => return None,
        };
        Some(rows.clone().and_then(|rows| {
            let mut doc = doc.clone();
            if hook_home == AGY_HOOK_HOME {
                doc.insert(AGY_NAME.to_owned(), Value::Object(rows));
                return Ok(doc);
            }
            let hooks = doc.entry("hooks".to_owned()).or_insert_with(|| Value::Object(Map::new()));
            place_rows(hooks.as_object_mut().ok_or("hooks field is not an object")?, rows);
            Ok(doc)
        }))
    }

    /// Each way `doc` differs from what the writer would leave, in plain words, a row or a tool fleet is never asked about
    /// first; empty when the writer would leave it as it is. None as in [`HookRows::written`].
    pub fn differences(&self, hook_home: &str, doc: &Map<String, Value>) -> Option<Result<Vec<String>, String>> {
        let written = match self.written(hook_home, doc)? {
            Ok(written) => written,
            Err(why) => return Some(Err(why)),
        };
        if written == *doc {
            return Some(Ok(Vec::new()));
        }
        let (had, wants) = (fleets(hook_home, doc), fleets(hook_home, &written));
        if had.is_empty() && !wants.is_empty() {
            return Some(Ok(vec!["no row of fleet's".to_owned()]));
        }
        let (mut unasked, mut other) = (Vec::new(), Vec::new());
        for want in &wants {
            let of_event: Vec<&Handler> = had.iter().filter(|h| h.event == want.event).collect();
            let event = &want.event;
            let [had] = of_event[..] else {
                if of_event.is_empty() {
                    unasked.push(format!("no {event} row"));
                } else {
                    other.push(format!("{} {event} rows of fleet's, not one", of_event.len()));
                }
                continue;
            };
            if had.matcher != want.matcher {
                match tools_not_asked(had.matcher, want.matcher) {
                    tools if tools.is_empty() => other.push(format!("{event} asks about other tools than fleet's row does")),
                    tools => unasked.push(format!("{event} does not ask about {}", named(&tools))),
                }
            }
            let (had, want) = (had.hook, want.hook);
            if had.get("command") != want.get("command") {
                other.push(format!("{event} runs another command than fleet writes now"));
            }
            if had.get("timeout") != want.get("timeout") {
                let seconds = |hook: &Value| hook.get("timeout").map_or("no limit".to_owned(), |t| format!("{t} s"));
                other.push(format!("{event} may take {}, not {}", seconds(had), seconds(want)));
            }
            if had.get("show_output") != want.get("show_output") {
                other.push(format!("{event} shows its output where fleet's row says otherwise"));
            }
        }
        for had in had.iter().filter(|had| !wants.iter().any(|want| want.event == had.event)) {
            other.push(format!("a {} row fleet does not write", had.event));
        }
        unasked.append(&mut other);
        if unasked.is_empty() {
            unasked.push("fleet's rows are grouped another way than fleet writes them".to_owned());
        }
        Some(Ok(unasked))
    }
}

/// One hook command of a file: its event, its group's matcher, and the hook itself.
struct Handler<'a> {
    event: &'a String,
    matcher: Option<&'a str>,
    hook: &'a Value,
}

/// Fleet's own hooks in a file of the kind `hook_home` names.
fn fleets<'a>(hook_home: &str, doc: &'a Map<String, Value>) -> Vec<Handler<'a>> {
    if hook_home == AGY_HOOK_HOME {
        handlers(doc.get(AGY_NAME), |_| true)
    } else {
        handlers(doc.get("hooks"), is_fleet)
    }
}

/// Every hook of one event map that `ours` takes: Claude's `{matcher, hooks: [...]}` groups and agy's bare handlers.
fn handlers(events: Option<&Value>, ours: impl Fn(&Value) -> bool) -> Vec<Handler<'_>> {
    let mut out = Vec::new();
    for (event, groups) in events.and_then(Value::as_object).into_iter().flatten() {
        for group in groups.as_array().into_iter().flatten() {
            let matcher = group.get("matcher").and_then(Value::as_str);
            let hooks = group.get("hooks").and_then(Value::as_array).map_or(std::slice::from_ref(group), Vec::as_slice);
            out.extend(hooks.iter().filter(|hook| ours(hook)).map(|hook| Handler { event, matcher, hook }));
        }
    }
    out
}

/// The tools `want` names that a row with the matcher `had` does not fire for.
fn tools_not_asked(had: Option<&str>, want: Option<&str>) -> Vec<String> {
    let all = |matcher: Option<&str>| matcher.is_none_or(|m| m.is_empty() || m == "*");
    if all(had) {
        return Vec::new();
    }
    if all(want) {
        return vec!["every tool".to_owned()];
    }
    let fires = had.and_then(|had| python(had).ok());
    want.unwrap_or_default().split('|').map(|name| name.trim_start_matches('^').trim_end_matches('$'))
        .filter(|name| fires.as_ref().is_none_or(|fires| !fires.is_match(name))).map(str::to_owned).collect()
}

/// The first few names, and how many more there are.
fn named(names: &[String]) -> String {
    const SHOWN: usize = 4;
    let shown = names[..names.len().min(SHOWN)].join(", ");
    if names.len() > SHOWN { format!("{shown} and {} more", names.len() - SHOWN) } else { shown }
}

/// The setting naming the Claude config homes fleet's hook rows are kept current in (gen3 scripts/deploy.py
/// `HOOK_HOMES_KEY`): glob patterns, `~` the fleet home's user, `{fleet_home}` the fleet home (crate::home::config_homes).
pub const HOOK_HOMES_KEY: &str = "door.hook_homes";

/// What one pass over the hook homes did ([`converge_homes`]): the settings files it rewrote, how many it found already
/// converged, how many homes hold no settings.json, and each file it would not touch, with why.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct HomesApplied {
    pub rewritten: Vec<PathBuf>,
    pub unchanged: usize,
    pub absent: usize,
    pub refused: Vec<String>,
}

impl HomesApplied {
    /// One line for the caller's report: counts, then each refusal by its file.
    pub fn line(&self) -> String {
        let mut out = format!("{} rewritten, {} unchanged, {} without settings.json", self.rewritten.len(), self.unchanged, self.absent);
        if !self.refused.is_empty() {
            out.push_str(&format!(", {} refused ({})", self.refused.len(), self.refused.join("; ")));
        }
        out
    }
}

/// Every listed home's `settings.json` converged on fleet's hook rows through the launch's one builder ([`fleet_rows`]),
/// the release's half of gen3's door hook switch (scripts/deploy.py `_switch_front_hooks` over `_hook_settings_paths`):
/// a home no seat launches from (~/.claude, ~/.claude-homes/*, an Orca profile home) never meets a launch, and Orca copies
/// ~/.claude's file into each profile it prepares, so a stale line there spread to every seat on the shared home (12-12:
/// 62 homes without FLEET_HOOK_RESTART_WAIT_MS, bridged by hand). A row in fleet's own form is rendered again in place, an
/// event fleet answers with no fleet row gets one, the owner's rows are kept, and a file already converged is not written.
/// A home with no settings.json is left without one (gen3 took only a file that exists); a file that will not read, or
/// holds a `hooks` that is not an object, is refused by name and the rest go on.
pub fn converge_homes(homes: &[PathBuf], settings: &Map<String, Value>) -> HomesApplied {
    let empty = std::collections::BTreeSet::new();
    converge_homes_with_code_mode(homes, settings, &empty, &empty, Path::new(""))
}

/// Setting naming the Claude Code config homes fleet renders seatconfig settings into (`seatconfig.claude_homes`).
pub const CLAUDE_HOMES_KEY: &str = "seatconfig.claude_homes";
/// Setting naming the seats whose Claude Code config home receives experimental code mode (`seatconfig.code_mode_seats`).
pub const CODE_MODE_SEATS_KEY: &str = "seatconfig.code_mode_seats";
/// Env key rendered into `<config_home>/settings.json` `env` for listed Claude Code homes (`fleetd/seatconfig.py` `CODE_MODE_ENV`).
pub const CODE_MODE_ENV: &str = "CLAUDE_CODE_EXPERIMENTAL_CODE_MODE";

/// Apply gen3 `seatconfig.with_code_mode` to one parsed `settings.json` object: sets
/// `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE = "1"` when `on` is true, or removes that key when `on` is false.
/// Preserves every other key and env entry; refuses a non-object `env`; never creates an empty `env` on removal.
pub(crate) fn with_code_mode(doc: &mut Map<String, Value>, on: bool) -> Result<bool, String> {
    match doc.get_mut("env") {
        None => {
            if !on {
                return Ok(false);
            }
            let mut env = Map::new();
            env.insert(CODE_MODE_ENV.to_owned(), Value::String("1".to_owned()));
            doc.insert("env".to_owned(), Value::Object(env));
            Ok(true)
        }
        Some(Value::Object(env)) => {
            if on {
                if env.get(CODE_MODE_ENV).and_then(Value::as_str) == Some("1") {
                    return Ok(false);
                }
                env.insert(CODE_MODE_ENV.to_owned(), Value::String("1".to_owned()));
                Ok(true)
            } else {
                Ok(env.remove(CODE_MODE_ENV).is_some())
            }
        }
        Some(_) => Err("its env is not an object: its code mode is left as it is".to_owned()),
    }
}

/// Converge `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` on one Claude home's `settings.json`.
/// Returns `Ok(true)` when rewritten, `Ok(false)` when unchanged (or absent when `!create_if_absent`).
pub(crate) fn converge_code_mode_file(home: &Path, on: bool, create_if_absent: bool) -> Result<bool, String> {
    let path = home.join("settings.json");
    let mut doc = match read_json_object(&path)? {
        Some(doc) => doc,
        None if create_if_absent && on => Map::new(),
        None => return Ok(false),
    };
    if !with_code_mode(&mut doc, on)? {
        return Ok(false);
    }
    write_json_object(&path, doc, false)?;
    Ok(true)
}

/// Converge every listed hook home's `settings.json` on fleet's hook rows and, for homes in `claude_homes` outside
/// `proxy_root`, on `env.CLAUDE_CODE_EXPERIMENTAL_CODE_MODE` (`"1"` when in `opted_homes`, removed otherwise).
/// Any home in `claude_homes` outside `proxy_root` not already in `homes` also has its code-mode word converged.
pub(crate) fn converge_homes_with_code_mode(
    homes: &[PathBuf],
    settings: &Map<String, Value>,
    claude_homes: &std::collections::BTreeSet<PathBuf>,
    opted_homes: &std::collections::BTreeSet<PathBuf>,
    proxy_root: &Path,
) -> HomesApplied {
    let mut out = HomesApplied::default();
    let mut seen: std::collections::BTreeSet<PathBuf> = std::collections::BTreeSet::new();
    let is_proxy = |real: &Path| !proxy_root.as_os_str().is_empty() && real.starts_with(proxy_root);
    for home in homes {
        let real = fs::canonicalize(home).unwrap_or_else(|_| home.clone());
        seen.insert(real.clone());
        let path = home.join("settings.json");
        let refuse = |why: String| format!("{}: {why}", path.display());
        let mut doc = match read_json_object(&path) {
            Ok(Some(doc)) => doc,
            Ok(None) => {
                out.absent += 1;
                continue;
            }
            Err(e) => {
                out.refused.push(refuse(e));
                continue;
            }
        };
        let hooks_changed = {
            let Some(hooks_obj) = doc.entry("hooks".to_string()).or_insert_with(|| Value::Object(Map::new())).as_object_mut() else {
                out.refused.push(refuse("hooks field is not an object".to_owned()));
                continue;
            };
            let before = hooks_obj.clone();
            if let Err(why) = fleet_rows(hooks_obj, settings, Shape::Claude) {
                out.refused.push(refuse(why));
                continue;
            }
            *hooks_obj != before
        };
        let cm_changed = if claude_homes.contains(&real) && !is_proxy(&real) {
            match with_code_mode(&mut doc, opted_homes.contains(&real)) {
                Ok(changed) => changed,
                Err(why) => {
                    out.refused.push(refuse(why));
                    continue;
                }
            }
        } else {
            false
        };
        if !hooks_changed && !cm_changed {
            out.unchanged += 1;
            continue;
        }
        match write_json_object(&path, doc, false) {
            Ok(()) => out.rewritten.push(path.clone()),
            Err(e) => out.refused.push(refuse(e)),
        }
    }
    for home in claude_homes {
        let real = fs::canonicalize(home).unwrap_or_else(|_| home.clone());
        if seen.contains(&real) || is_proxy(&real) {
            continue;
        }
        let path = home.join("settings.json");
        let refuse = |why: String| format!("{}: {why}", path.display());
        let mut doc = match read_json_object(&path) {
            Ok(Some(doc)) => doc,
            Ok(None) => {
                out.absent += 1;
                continue;
            }
            Err(e) => {
                out.refused.push(refuse(e));
                continue;
            }
        };
        match with_code_mode(&mut doc, opted_homes.contains(&real)) {
            Ok(false) => out.unchanged += 1,
            Ok(true) => match write_json_object(&path, doc, false) {
                Ok(()) => out.rewritten.push(path),
                Err(e) => out.refused.push(refuse(e)),
            },
            Err(why) => out.refused.push(refuse(why)),
        }
    }
    out
}

/// Parse `seats.devin_mcp_servers` `<server>=<https url>` words; any malformed word refuses.
pub fn parse_devin_mcp_servers(settings: &Map<String, Value>) -> Result<Vec<(String, String)>, String> {
    let Some(raw) = settings.get(DEVIN_MCP_KEY) else { return Ok(Vec::new()) };
    let words = raw.as_array().ok_or_else(|| format!("{DEVIN_MCP_KEY} must be a list of `<server>=<https url>` words"))?;
    let mut out: Vec<(String, String)> = Vec::new();
    for item in words {
        let word = item.as_str().ok_or_else(|| format!("{DEVIN_MCP_KEY} word {item} is not `<server>=<https url>`"))?;
        let Some((name_raw, url_raw)) = word.split_once('=') else {
            return Err(format!("{DEVIN_MCP_KEY} word {word:?} is not `<server>=<https url>`"));
        };
        let (name, url) = (name_raw.trim(), url_raw.trim());
        let name_ok = !name.is_empty() && !matches!(name, "." | "..")
            && name.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'));
        let host = url.strip_prefix("https://").unwrap_or("");
        let url_ok = !host.is_empty() && !host.starts_with('/') && !url.chars().any(char::is_whitespace);
        if !name_ok || !url_ok {
            return Err(format!("{DEVIN_MCP_KEY} word {word:?} is not `<server>=<https url>`"));
        }
        if let Some(slot) = out.iter_mut().find(|(k, _)| k == name) {
            slot.1 = url.to_string();
        } else {
            out.push((name.to_string(), url.to_string()));
        }
    }
    Ok(out)
}

/// True when `path` is a nonempty, private (`0600`), owned regular file; false when absent or empty.
fn header_present(path: &Path) -> Result<bool, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(format!("MCP header file {} could not be read safely ({e})", path.display())),
    };
    if !meta.file_type().is_file() || meta.uid() != effective_uid() || (meta.mode() & 0o077) != 0 {
        return Err(format!("MCP header file {} is not a private owned regular file", path.display()));
    }
    Ok(meta.len() > 0)
}

fn is_fleet_mcp(entry: &Value, header: &str) -> bool {
    let Some(obj) = entry.as_object() else { return false };
    if obj.get("command").and_then(Value::as_str) != Some("npx") { return false; }
    let Some(args) = obj.get("args").and_then(Value::as_array) else { return false };
    let n = args.len();
    n >= 2 && args.iter().any(|a| a.as_str() == Some("mcp-remote"))
        && args[n - 2].as_str() == Some("--header-file")
        && args[n - 1].as_str() == Some(header)
}

/// Render `<config_dir>/mcp_config.json` stdio `--header-file` entries for every configured Devin MCP
/// server whose private header file is minted. Returns `Ok(true)` if written, `Ok(false)` if unchanged.
pub fn ensure_devin_mcp(config_dir: &Path, settings: &Map<String, Value>) -> Result<bool, String> {
    let servers = parse_devin_mcp_servers(settings)?;
    if servers.is_empty() { return Ok(false); }
    let path = config_dir.join("mcp_config.json");
    let (existed, mut doc) = match read_json_object(&path).map_err(|e| format!("{}: {e}", path.display()))? {
        Some(obj) => (true, obj),
        None => (false, Map::new()),
    };
    let listed = match doc.get("mcpServers") {
        None => Map::new(),
        Some(Value::Object(map)) => map.clone(),
        Some(_) => return Err(format!("{} has an mcpServers value that is not an object", path.display())),
    };
    let mut out = listed.clone();
    for (name, url) in servers {
        let header_path = config_dir.join(format!("{name}.headers"));
        let header = header_path.to_string_lossy().into_owned();
        let entry = json!({"command": "npx", "args": ["-y", "mcp-remote", url, "--header-file", header]});
        let existing = out.get(&name);
        if header_present(&header_path)? {
            if existing == Some(&entry) || existing.is_some_and(|e| !is_fleet_mcp(e, &header)) { continue; }
            out.insert(name, entry);
        } else if existing.is_some_and(|e| is_fleet_mcp(e, &header)) {
            out.remove(&name);
        }
    }
    if (existed && out == listed) || (!existed && out.is_empty()) { return Ok(false); }
    if out.is_empty() { doc.remove("mcpServers"); } else { doc.insert("mcpServers".to_string(), Value::Object(out)); }
    write_json_object(&path, doc, true).map_err(|e| format!("write {}: {e}", path.display()))?;
    Ok(true)
}

#[cfg(test)]
mod hardening_audit_tests {
    use super::*;

    /// `fleet seat start --dry-run` refuses before it prints when the family declares no hook home
    /// (`require_prompt_hook`). Grok loads the user's Claude hooks (gen3 84ae53e67593, remeasured
    /// 12-11: `grok inspect` lists them `[claude]` and does not run Cursor's own hooks.json), so the
    /// catalog home is `claude-settings`, the same word cursor uses. The wake stays the pane.
    #[test]
    fn grok_start_dry_run_sees_a_claude_settings_prompt_hook() {
        let grok = crate::recipe::row_named("grok").expect("grok row");
        assert_eq!(grok.hooks, Some("claude-settings"));
        assert!(grok.hookless(), "declaring the hook home does not make a grok seat wake itself");
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::VENDOR_CLI));
        record.insert("cli".into(), json!("grok"));
        let family = require_prompt_hook("fleet-rebuild-grok", &record)
            .expect("start --dry-run's prompt-hook check");
        assert_eq!(family.name, "grok");
        assert_eq!(family.hooks, Some("claude-settings"));
    }


    /// A claude-settings home with no hooks gets fleet's real hook set, never the dead stub
    /// `fleet hook UserPromptSubmit` ("unknown command hook"). Each Claude event runs the
    /// `: fleet move_seat front-seats; ... exec <front-seats/$FLEET_CHAT_NAME or live>/bin/fleetc hook` line,
    /// and a hook already present is kept, never doubled.
    #[test]
    fn a_claude_settings_home_gets_the_real_hook_set_and_keeps_what_is_there() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let mut settings = Map::new();
        settings.insert("release.gen5_follow.hook_sock".into(), json!("/run/fleetd-seat.sock"));
        settings.insert("release.gen5_follow.estate_root".into(), json!("/estate"));
        settings.insert("seats.artifact_root".into(), json!("/artifacts"));
        settings.insert(RESTART_WAIT_KEY.into(), json!(3000));
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::VENDOR_CLI));
        record.insert("cli".into(), json!("grok"));
        record.insert("config_home".into(), json!(dir.to_str().unwrap()));
        ensure_for_seat("fleet-rebuild-grok", &record, &settings).expect("install");
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let hooks = doc["hooks"].as_object().expect("hooks");
        for ev in ["UserPromptSubmit", "PreToolUse", "PostToolUse", "Stop", "SessionStart", "PreCompact"] {
            let row = hooks.get(ev).unwrap_or_else(|| panic!("{ev} is installed: {doc}"));
            let cmd = row[0]["hooks"][0]["command"].as_str().unwrap();
            assert!(cmd.starts_with(": fleet move_seat front-seats;"), "{ev}: {cmd}");
            assert!(cmd.contains("/bin/fleetc hook"), "{ev}: {cmd}");
            assert!(cmd.contains("/run/fleetd-seat.sock"), "{ev}: {cmd}");
            assert!(!cmd.contains("fleet hook UserPromptSubmit"), "{ev}: the dead stub: {cmd}");
            assert!(row[0]["hooks"][0]["timeout"].is_number(), "{ev} carries its timeout");
        }
        // The pin the release door writes (door.rs seat-pin: <seats.artifact_root>/front-seats/<seat>), else the gen5
        // estate's live client, each given its patience in milliseconds under the harness's timeout in seconds.
        let ups = hooks["UserPromptSubmit"][0]["hooks"][0]["command"].as_str().unwrap();
        assert!(ups.contains("[ -L /artifacts/front-seats/\"$FLEET_CHAT_NAME\" ]"), "the pin: {ups}");
        assert!(ups.contains("exec /estate/live/bin/fleetc hook --sock /run/fleetd-seat.sock --timeout 10000 "), "the live client: {ups}");
        assert!(ups.contains("FLEET_HOOK_PATIENCE_MS=10000 "), "the client's patience is milliseconds: {ups}");
        assert_eq!(hooks["UserPromptSubmit"][0]["hooks"][0]["timeout"], json!(15));
        let pre = hooks["PreToolUse"][0]["matcher"].as_str().unwrap();
        assert!(pre.starts_with("Bash|Monitor|Read|Write|Edit|MultiEdit|NotebookEdit|Agent|^Task$|^TaskStop$|Workflow|Skill|SendMessage|Grep|Glob|^run_terminal_command$"), "{pre}");
        assert_eq!(hooks["PostToolUse"][0]["matcher"], json!("*"));
        // A second install changes nothing: each event keeps one row, and its command is not doubled.
        ensure_for_seat("fleet-rebuild-grok", &record, &settings).expect("reinstall");
        let doc2: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        for (ev, rows) in doc2["hooks"].as_object().unwrap() {
            assert_eq!(rows.as_array().unwrap().len(), 1, "{ev} is doubled: {rows}");
            let cmd = rows[0]["hooks"][0]["command"].as_str().unwrap();
            assert_eq!(cmd.matches("/bin/fleetc hook").count(), 2, "{ev}'s command is doubled: {cmd}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    /// The shared home's line as the 12-12 swap found it (meta 3d387d25): rendered by an older writer without
    /// FLEET_HOOK_RESTART_WAIT_MS and on the old front/bin path, copied by Orca's profile setup from ~/.claude, so its
    /// hooks waited ~250 ms across a front restart and failed the dial. A launch renders every row in fleet's form
    /// again through the one line builder: the restart wait comes from fleetd.hook_restart_wait_ms (2800 here, not the
    /// shipped 3000, so a literal cannot pass), the row's matcher and timeout from seathooks.events, the owner's own rows are
    /// untouched, and a second launch writes nothing. On the live paths the render is byte-for-byte the bridged line.
    #[test]
    fn a_stale_fleet_hook_line_converges_on_the_restart_wait_setting() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let g = "/srv/fleet/_global";
        let stale = |patience: u32, client: &str| format!(
            ": fleet move_seat front-seats; case \"${{FLEET_CHAT_NAME-}}\" in \"\"|*/*|.|..) ;; *) if [ -L {g}/artifacts/fleet/front-seats/\"$FLEET_CHAT_NAME\" ]; then FLEET_HOOK_PATIENCE_MS={patience} exec {g}/artifacts/fleet/front-seats/\"$FLEET_CHAT_NAME\"/bin/fleetc hook --sock {g}/fleetd-front/run/fleetd-seat.sock --timeout {patience} --hello 2000; fi ;; esac; FLEET_HOOK_PATIENCE_MS={patience} exec {g}/artifacts/fleet/{client}/bin/fleetc hook --sock {g}/fleetd-front/run/fleetd-seat.sock --timeout {patience} --hello 2000");
        let owner = "bash \"$HOME/.claude/hooks/owner-own.sh\" ambient";
        let narrow = "Bash|Monitor|Write|Edit|MultiEdit|NotebookEdit|Agent|^Task$|Workflow|Skill|SendMessage";
        fs::write(&path, serde_json::to_vec_pretty(&json!({"hooks": {
            "UserPromptSubmit": [{"hooks": [{"type": "command", "command": owner}]},
                                 {"hooks": [{"type": "command", "command": stale(10000, "front"), "timeout": 15}]}],
            "PreToolUse": [{"matcher": narrow, "hooks": [{"type": "command", "command": stale(8000, "gen5/live"), "timeout": 13}]}],
            "SubagentStop": [{"matcher": "*", "hooks": [{"type": "command", "command": stale(3000, "gen5/live"), "timeout": 7}]}],
            "PreCompact": [{"hooks": [{"type": "command", "command": stale(6000, "gen5/live"), "timeout": 3}]}],
        }})).unwrap()).unwrap();
        let mut settings = Map::new();
        settings.insert(HOOK_SOCK_KEY.into(), json!(format!("{g}/fleetd-front/run/fleetd-seat.sock")));
        settings.insert(ESTATE_ROOT_KEY.into(), json!(format!("{g}/artifacts/fleet/gen5")));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!(format!("{g}/artifacts/fleet")));
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
        record.insert("config_home".into(), json!(dir.to_str().unwrap()));
        assert_eq!(family_of(&record).and_then(|f| f.hooks), Some("claude-settings"), "a claude seat's home");
        let refused = ensure_for_seat("seat-a", &record, &settings).expect_err("no restart wait setting");
        assert!(refused.contains(RESTART_WAIT_KEY), "the refusal names the setting: {refused}");
        settings.insert(RESTART_WAIT_KEY.into(), json!(2800));
        ensure_for_seat("seat-a", &record, &settings).expect("converge");
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let ups = &doc["hooks"]["UserPromptSubmit"];
        assert_eq!(ups[0]["hooks"][0]["command"], json!(owner), "the owner's own row is untouched: {ups}");
        let cmd = ups[1]["hooks"][0]["command"].as_str().unwrap();
        assert_eq!(cmd.matches(" GOMAXPROCS=1 FLEET_HOOK_RESTART_WAIT_MS=2800 FLEET_HOOK_PATIENCE_MS=10000 exec ").count(), 2, "both clients wait, on one processor: {cmd}");
        assert!(!cmd.contains("/front/bin/fleetc"), "the old path is gone: {cmd}");
        assert_eq!(ups.as_array().unwrap().len(), 2, "never doubled: {ups}");
        let ptu = &doc["hooks"]["PreToolUse"][0];
        assert!(ptu["matcher"].as_str().unwrap().contains("|Read|"), "the row fires for what seathooks.events lists: {ptu}");
        assert_eq!(ptu["hooks"][0]["timeout"], json!(13), "seathooks.events' timeout");
        // A row whose timeout left no room for the client's patience gets the setting's, and so its patience.
        assert_eq!(doc["hooks"]["PreCompact"][0]["hooks"][0]["timeout"], json!(10));
        assert!(doc["hooks"]["PreCompact"][0]["hooks"][0]["command"].as_str().unwrap().contains("FLEET_HOOK_RESTART_WAIT_MS=2800 FLEET_HOOK_PATIENCE_MS=6000 exec "));
        // On the live layout (the global's artifacts/fleet, its gen5 estate and front socket), with the shipped 3000, the
        // render is the line the 12-12 bridge wrote into the shared home, and the processor cap 12-16 put before it.
        settings.insert(RESTART_WAIT_KEY.into(), json!(3000));
        ensure_for_seat("seat-a", &record, &settings).expect("converge at 3000");
        let bridged = stale(3000, "gen5/live").replace("FLEET_HOOK_PATIENCE_MS=", "GOMAXPROCS=1 FLEET_HOOK_RESTART_WAIT_MS=3000 FLEET_HOOK_PATIENCE_MS=");
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(doc["hooks"]["SubagentStop"][0]["hooks"][0]["command"], json!(bridged));
        // A launch that finds the file already converged writes nothing.
        let stamp = fs::metadata(&path).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        ensure_for_seat("seat-a", &record, &settings).expect("again");
        assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), stamp, "an unchanged home is not rewritten");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The release's pass over the hook homes (gen3 deploy.py _switch_front_hooks over door.hook_homes): a home no seat
    /// launches from (~/.claude, whose file Orca copies into each profile) converges on the launch's line in one pass, its
    /// owner's row kept; a home already converged is not written; a home with no settings.json is not given one; a file
    /// that will not read is refused by name and the others still converge.
    #[test]
    fn one_pass_converges_every_listed_home_and_touches_nothing_else() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        let [stale, done, bare, broken] = ["claude", "profile-a", "profile-b", "profile-c"].map(|h| dir.join(h));
        for h in [&stale, &done, &bare, &broken] {
            fs::create_dir_all(h).unwrap();
        }
        let owner = "bash \"$HOME/.claude/hooks/owner-own.sh\" ambient";
        let old = ": fleet move_seat front-seats; FLEET_HOOK_PATIENCE_MS=10000 exec /old/front/bin/fleetc hook --sock /old.sock --timeout 10000 --hello 2000";
        let stale_doc = json!({"model": "opus", "hooks": {"UserPromptSubmit": [
            {"hooks": [{"type": "command", "command": owner}]},
            {"hooks": [{"type": "command", "command": old, "timeout": 15}]},
        ]}});
        fs::write(stale.join("settings.json"), serde_json::to_vec_pretty(&stale_doc).unwrap()).unwrap();
        fs::write(done.join("settings.json"), b"{}").unwrap();
        fs::write(broken.join("settings.json"), b"{not json").unwrap();
        let mut settings = Map::new();
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        settings.insert(RESTART_WAIT_KEY.into(), json!(2700));
        // The converged home is converged once beforehand, so the pass under test finds it current.
        assert_eq!(converge_homes(std::slice::from_ref(&done), &settings).rewritten, vec![done.join("settings.json")]);
        let stamp = fs::metadata(done.join("settings.json")).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        let got = converge_homes(&[stale.clone(), done.clone(), bare.clone(), broken.clone()], &settings);
        assert_eq!(got.rewritten, vec![stale.join("settings.json")], "{got:?}");
        assert_eq!((got.unchanged, got.absent), (1, 1), "{got:?}");
        assert_eq!(got.refused.len(), 1, "{got:?}");
        assert!(got.refused[0].starts_with(&broken.join("settings.json").display().to_string()), "refused by name: {got:?}");
        assert!(got.line().starts_with("1 rewritten, 1 unchanged, 1 without settings.json, 1 refused ("), "{}", got.line());
        let doc: Value = serde_json::from_str(&fs::read_to_string(stale.join("settings.json")).unwrap()).unwrap();
        assert_eq!(doc["model"], json!("opus"), "the home's other keys are kept");
        let ups = doc["hooks"]["UserPromptSubmit"].as_array().unwrap();
        assert_eq!(ups.len(), 2, "never doubled: {ups:?}");
        assert_eq!(ups[0]["hooks"][0]["command"], json!(owner), "the owner's row is untouched");
        let cmd = ups[1]["hooks"][0]["command"].as_str().unwrap();
        assert!(cmd.contains("FLEET_HOOK_RESTART_WAIT_MS=2700 FLEET_HOOK_PATIENCE_MS=10000 exec /estate/live/bin/fleetc hook --sock /run/fleetd-seat.sock"), "{cmd}");
        assert!(!cmd.contains("/old/"), "the stale path is gone: {cmd}");
        assert!(doc["hooks"]["Stop"][0]["hooks"][0]["command"].as_str().unwrap().starts_with(MARK), "an event with no fleet row gets one");
        assert_eq!(fs::metadata(done.join("settings.json")).unwrap().modified().unwrap(), stamp, "an unchanged home is not rewritten");
        assert!(!bare.join("settings.json").exists(), "a home with no settings.json is not given one");
        assert_eq!(fs::read(broken.join("settings.json")).unwrap(), b"{not json", "a refused file is left as it was");
        // A second pass finds every file current.
        let again = converge_homes(&[stale, done], &settings);
        assert_eq!((again.rewritten.len(), again.unchanged), (0, 2), "{again:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A stranger's own hook that only mentions fleet's client mid-command is never fleet's to replace
    /// (meta 12-16): `is_fleet` matches the command's start — its mark, or env assignments and `exec`
    /// leading `/bin/fleetc hook` — so those rows keep their bytes while real fleet rows, marked or
    /// legacy, still converge to the one rendered row.
    #[test]
    fn a_strangers_hook_mentioning_the_client_survives_the_render() {
        let dir = std::env::temp_dir().join(format!("sav-hooks-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("settings.json");
        let mentions = "python3 \"$HOME/.claude/hooks/notes.py\" --doc \"wraps /bin/fleetc hook output\"";
        let execs_other = "exec /opt/stranger/bin/my-hook /bin/fleetc hook --not-ours";
        let legacy = "FLEET_HOOK_PATIENCE_MS=10000 exec /old/front/bin/fleetc hook --sock /old.sock --timeout 10000 --hello 2000";
        let marked = ": fleet move_seat front-seats; FLEET_HOOK_PATIENCE_MS=5000 exec /old/live/bin/fleetc hook --sock /old.sock --timeout 5000 --hello 2000";
        fs::write(&path, serde_json::to_vec_pretty(&json!({"hooks": {
            "PreToolUse": [
                {"matcher": "Bash", "hooks": [{"type": "command", "command": mentions}]},
                {"hooks": [{"type": "command", "command": execs_other}]},
                {"hooks": [{"type": "command", "command": legacy}]},
                {"hooks": [{"type": "command", "command": marked}]},
            ],
        }})).unwrap()).unwrap();
        let mut settings = Map::new();
        settings.insert(HOOK_SOCK_KEY.into(), json!("/run/fleetd-seat.sock"));
        settings.insert(ESTATE_ROOT_KEY.into(), json!("/estate"));
        settings.insert(ARTIFACT_ROOT_KEY.into(), json!("/artifacts"));
        settings.insert(RESTART_WAIT_KEY.into(), json!(2700));
        let mut record = Map::new();
        record.insert("harness".into(), json!(crate::recipe::CLAUDE_NATIVE));
        record.insert("config_home".into(), json!(dir.to_str().unwrap()));
        ensure_for_seat("fixture-claude", &record, &settings).expect("converge");
        let doc: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        let groups = doc["hooks"]["PreToolUse"].as_array().unwrap();
        let commands: Vec<&str> = groups.iter()
            .flat_map(|g| g["hooks"].as_array().unwrap().iter())
            .filter_map(|h| h["command"].as_str())
            .collect();
        assert!(commands.contains(&mentions), "a mid-command mention is not ours: {commands:?}");
        assert!(commands.contains(&execs_other), "another binary's exec is not ours: {commands:?}");
        assert!(!commands.contains(&legacy) && !commands.contains(&marked), "fleet's own rows converge: {commands:?}");
        assert_eq!(groups.iter().filter(|g| g["hooks"].as_array().unwrap().iter()
            .any(|h| h["command"].as_str().is_some_and(|c| c.starts_with(MARK)))).count(), 1,
            "one fleet row stands where the first fleet command did: {groups:?}");
        assert_eq!(groups[0]["matcher"], json!("Bash"), "the stranger's matcher and place are kept: {groups:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn devin_mcp_rejects_dot_names_empty_host_and_whitespace_urls() {
        for bad in [
            ".=https://example.com/mcp",
            "..=https://example.com/mcp",
            "srv=https://",
            "srv=https:///path",
            "srv=https://example.com/a b",
        ] {
            let mut settings = Map::new();
            settings.insert(DEVIN_MCP_KEY.to_owned(), json!([bad]));
            assert!(parse_devin_mcp_servers(&settings).is_err(), "must reject {bad:?}");
        }
        let mut ok_settings = Map::new();
        ok_settings.insert(DEVIN_MCP_KEY.to_owned(), json!(["srv=https://example.com/mcp"]));
        assert_eq!(
            parse_devin_mcp_servers(&ok_settings).unwrap(),
            vec![("srv".to_owned(), "https://example.com/mcp".to_owned())]
        );
    }
}
