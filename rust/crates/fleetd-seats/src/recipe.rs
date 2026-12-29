
use crate::census::SHELL_COMMS;
use crate::pytext::py_repr;
use crate::Error;

/// One setting, read three ways that never collapse into each other.
///
/// This is the ruling made concrete: a home that did not answer ([`Unreadable`]) is not a home that
/// answered nothing ([`Absent`]). A consumer that must act picks a policy for `Unreadable`; it may not
/// silently treat it as `Absent`.
///
/// [`Unreadable`]: Lookup::Unreadable
/// [`Absent`]: Lookup::Absent
#[derive(Debug, Clone, PartialEq)]
pub enum Lookup {
    /// The key is not in this home's catalog. The benign default applies, and it is a known absence.
    Absent,
    Value(serde_json::Value),
    /// The home could not be read at all: a catalog that would not decode, a store that would not open.
    /// UNKNOWN — never `Absent`, never a value.
    Unreadable(String),
}

impl Lookup {

    /// Is this an unreadable read (UNKNOWN)?
    pub fn is_unreadable(&self) -> bool { matches!(self, Lookup::Unreadable(_)) }

    /// The value, when the key read to one.
    pub fn value(&self) -> Option<&serde_json::Value> {
        match self {
            Lookup::Value(value) => Some(value),
            _ => None,
        }
    }

    /// The value as text, when the key read to a string.
    pub fn text(&self) -> Option<String> {
        self.value()?.as_str().map(str::to_owned)
    }
}

/// The home a recipe reads its settings from.
pub trait Settings {
    /// Read `key`. Absent is [`Lookup::Absent`], an unreadable catalog is [`Lookup::Unreadable`].
    fn setting(&self, key: &str) -> Lookup;
}

/// How a turn is measured: the hook record, or the coordinator's row plus the pane's last output.
pub const TURN_HOOKS: &str = "hooks";
pub const TURN_DRIVER: &str = "driver";

pub const CLAUDE_NATIVE: &str = "claude-native";
pub const CLAUDE_PROXY: &str = "claude-proxy";
pub const VENDOR_CLI: &str = "vendor-cli";

pub fn turn_source(harness: &str) -> &'static str {
    if harness == VENDOR_CLI {
        TURN_DRIVER
    } else { TURN_HOOKS }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meter {
    /// Stable across readings.
    pub id: &'static str,
    /// One of [`METER_KINDS`].
    pub kind: &'static str,
    /// One of [`COUNTS`].
    pub counts: &'static str,
    /// Its span when it has one.
    pub window_mins: Option<i64>,
    /// The reader that measures it; None: unmeasured.
    pub source: Option<&'static str>,
    /// The configured ceiling in `counts`' unit; None: the vendor publishes no number.
    pub limit: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fold {
    /// The token count a fold aims at.
    pub target: i64,
    /// The low end of the acceptable band.
    pub low: i64,
    /// The high end of the acceptable band.
    pub high: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct FoldPort {
    /// cv `--harness` name; None: no port, fold stays Claude-only.
    pub cv: Option<&'static str>,
    /// The harness's real context window in tokens.
    pub window: Option<i64>,
    /// The pane line that resumes a placed session, `{session}` filled.
    pub resume: Option<&'static str>,
    /// Regex, one capture group = the session id, matched against a seat process's open descriptors.
    pub session_path: Option<&'static str>,
    /// The argv tail that resumes one through the family's own CLI, `{session}` filled.
    pub resume_argv: Option<&'static str>,
    /// The CLI only fills its input box with a first-turn word when it reopens a session, so a resume types that turn
    /// into the pane instead.
    pub resume_types_first_turn: bool,
    /// The prefix cv's catalog puts before the family's native session id.
    pub cv_id_prefix: Option<&'static str>,
    /// `cv port --thinking` for the read-out.
    pub cv_thinking: Option<&'static str>,
    /// fleet's own writer for the family's store; None: cv ports the fold back.
    pub writer: Option<&'static str>,
    pub session_store: Option<&'static str>,
    /// Every entry of the family's store its reader (cv) reads for one session, as `session_store` templates: a carry
    /// reads the session from a quiet copy holding links to these and nothing else (crate::foldcarry::snapshot_home).
    pub session_entries: &'static [&'static str],
    /// The shape of a session id fleet CHOOSES for a fresh start (`{id}` = random hex), for a CLI whose own id is
    /// picked at launch and that no hook reports (opencode2): the start's line resumes it and its record names it.
    /// None: fleet never mints one, so the family's launch line is unchanged.
    pub mint_session: Option<&'static str>,
}

impl FoldPort {
    /// The session id a fresh start runs: this port's shape with `{id}` filled by `hex`; None when the row names no
    /// shape (fleet mints nothing for it).
    pub fn minted(&self, hex: &str) -> Option<String> {
        self.mint_session.map(|shape| shape.replace("{id}", hex))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct McpSource {
    /// Config files each holding one `mcpServers` map (`~`, `{worktree}`, `*` a glob).
    pub files: &'static [&'static str],
    /// The CLI's own listing verb, for a CLI that imports servers from other tools' configs.
    pub argv: &'static [&'static str],
    /// Why the family loads no MCP server at all (the roster says "not applicable").
    pub none: Option<&'static str>,
}

#[derive(Debug, Clone)]
pub struct Family {
    /// The word a record names (its `cli` for a vendor CLI).
    pub name: &'static str,
    /// The transport this row serves.
    pub harness: &'static str,
    /// The catalog CLI word.
    pub cli: Option<&'static str>,
    /// Every process name its CLI runs under, for one that runs under more than `cli`: a process is named for the file or
    /// link that started it.
    pub comms: &'static [&'static str],
    /// The turn source.
    pub turn: &'static str,
    /// Where its hook config is written (claude-settings, gemini-hooks, codex-hooks, devin-config, cursor-hooks or opencode-plugin); None: a hookless CLI.
    pub hooks: Option<&'static str>,
    /// Whether it speaks ACP.
    pub acp: bool,
    /// Its meters.
    pub meters: &'static [Meter],
    /// Its fold target, or None for the seat's own window rule.
    pub fold: Option<Fold>,
    /// Its fold port, or None: the family folds only through the Claude path.
    pub port: Option<FoldPort>,
    /// native, other-model, or none.
    pub compaction: &'static str,
    /// How its agent may push ([`PUSHES`]).
    pub push: &'static str,
    /// The runtime labels a join reads ([`RUNTIME_LABELS`]), for a transport row.
    pub labels: &'static [(&'static str, &'static str)],
    /// Idle, it starts a turn when a background command it ran ends (None: unmeasured).
    pub wakes_itself: Option<bool>,
    /// Its CLI takes a typed line while a turn runs.
    pub mid_turn_input: bool,
    /// Its CLI keeps a loop of its own that the goal prompt arms (Claude Code's `/loop`): the boot brief tells it the arming line.
    pub own_loop: bool,
    /// The model ids a claude-proxy family serves.
    pub models: &'static [&'static str],
    /// The launcher this family's seats run behind, when the seat's process is that launcher and not the CLI.
    pub launcher: Option<Launcher>,
    /// The env name a vendor process's config home is read from.
    pub home_env: &'static str,
    /// The session file its launcher keeps under the run dir and resumes at EVERY start.
    pub own_session: Option<&'static str>,
    /// What, typed at its prompt, ends the CLI.
    pub exit_text: Option<&'static str>,
    /// Regex on its pane's last lines: its CLI's own words for an agent that died under a live CLI.
    pub lost_regex: Option<&'static str>,
    /// Where its seats' MCP servers are declared.
    pub mcp: Option<McpSource>,
    /// The most bytes of one rules file its CLI reads, the rest cut; None: no limit is known.
    pub rules_file_max: Option<usize>,
    /// The reader of a seat's context fill from its CLI's own store, by its name in `vendorctx.READERS`.
    pub context: Option<&'static str>,
    /// The argv tail that has the CLI run a first prompt and stay interactive, `{prompt}` filled as one word.
    pub first_turn_argv: Option<&'static str>,
    /// The argv tail that takes `first_turn_argv`'s place for a headless helper: the CLI runs that one prompt with no
    /// terminal and exits. None: unmeasured, and its helper is started as its seat is.
    pub print_argv: Option<&'static str>,
    /// Regex on the title of the limit DIALOG drawn over the composer (`harnesses.py` `wall_dialog`).
    pub wall_dialog: Option<&'static str>,
    /// Regex on the pane line printed when a turn finishes (`harnesses.py` `turn_end`).
    pub turn_end: Option<&'static str>,
    /// Regex on its pane's last rows: its CLI's input box with no turn under way, whatever the box holds. None for a CLI
    /// whose screen does not tell the two apart once the box holds text.
    pub no_turn: Option<&'static str>,
}

impl Family {
    pub fn hookless(&self) -> bool { self.turn == TURN_DRIVER && !(self.hooks.is_some() && self.wakes_itself == Some(true)) }

    pub fn launches(&self, agent_cmd: Option<&str>) -> bool {
        match self.launcher {
            None => true,
            Some(launcher) => launcher.matches(agent_cmd.unwrap_or("")),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Launcher {
    /// `pi_local.py seat` as a word, preceded by a separator or the line start and followed by space or end.
    PiLocal,
}

impl Launcher {
    /// Does `text` run behind this launcher? (`re.search("(?:^|[\\s/])pi_local\\.py\\s+seat(?:\\s|$)", text)`.)
    pub fn matches(self, text: &str) -> bool {
        match self {
            Launcher::PiLocal => {
                let needle = "pi_local.py";
                let bytes = text.as_bytes();
                let mut from = 0;
                while let Some(at) = text[from..].find(needle).map(|i| from + i) {
                    let after = at + needle.len();
                    // `(?:^|[\s/])` before the word.
                    let before_ok = at > 0
                        && (bytes[at - 1] == b'/' || (bytes[at - 1] as char).is_ascii_whitespace());
                    // `\s+seat` with at least one whitespace, then `(?:\s|$)`.
                    let rest = &text[after..];
                    let lead_ws = rest.len() - rest.trim_start().len();
                    let after_word = &rest[lead_ws..];
                    let seat_ok = lead_ws > 0 && after_word.starts_with("seat");
                    let tail_ok = seat_ok
                        && after_word.as_bytes()[4..]
                            .first()
                            .map(|b| (*b as char).is_ascii_whitespace())
                            .unwrap_or(true);
                    if before_ok && tail_ok { return true; }
                    from = after;
                }
                false
            }
        }
    }
}

pub const RUNTIME_LABELS_NATIVE: &[(&str, &str)] =
    &[("FLEET_AGENT_HARNESS", "claude"), ("FLEET_MODEL_BACKEND", "native")];
pub const RUNTIME_LABELS_PROXY: &[(&str, &str)] =
    &[("FLEET_AGENT_HARNESS", "claude"), ("FLEET_MODEL_BACKEND", "proxy")];
pub const RUNTIME_LABELS_VENDOR: &[(&str, &str)] =
    &[("FLEET_AGENT_HARNESS", VENDOR_CLI), ("FLEET_MODEL_BACKEND", VENDOR_CLI)];

const FAMILY_BASE: Family = Family {
    rules_file_max: None,
    name: "", harness: VENDOR_CLI, cli: None, comms: &[], turn: TURN_DRIVER, hooks: None, acp: false,
    meters: &[], fold: None, port: None, compaction: "native", push: "agent", labels: &[],
    wakes_itself: None, mid_turn_input: false, own_loop: false, models: &[], launcher: None,
    home_env: "XDG_CONFIG_HOME", own_session: None, exit_text: None, lost_regex: None,
    mcp: None, context: None, first_turn_argv: None, print_argv: None, wall_dialog: None, turn_end: None, no_turn: None,
};
const FOLD_PORT_BASE: FoldPort = FoldPort {
    cv: None, window: None, resume: None, session_path: None, resume_argv: None, resume_types_first_turn: false,
    cv_id_prefix: None, cv_thinking: None, writer: None, session_store: None, session_entries: &[], mint_session: None,
};

pub static TRANSPORTS: &[Family] = &[
    Family { name: CLAUDE_NATIVE, harness: CLAUDE_NATIVE, turn: TURN_HOOKS, hooks: Some("claude-settings"), labels: RUNTIME_LABELS_NATIVE, first_turn_argv: Some("{prompt}"), own_loop: true, ..FAMILY_BASE },
    Family { name: CLAUDE_PROXY, harness: CLAUDE_PROXY, turn: TURN_HOOKS, hooks: Some("claude-settings"), labels: RUNTIME_LABELS_PROXY, first_turn_argv: Some("{prompt}"), own_loop: true, ..FAMILY_BASE },
    Family { name: VENDOR_CLI, labels: RUNTIME_LABELS_VENDOR, ..FAMILY_BASE },
];


static AGY_METERS: &[Meter] = &[
    Meter { id: "5h", kind: "session", counts: "opaque", window_mins: Some(300), source: Some("vendorread"), limit: None },
    Meter { id: "weekly", kind: "weekly", counts: "opaque", window_mins: Some(10080), source: Some("vendorread"), limit: None },
];
static AGY_PORT: FoldPort = FoldPort {
    session_path: Some(r"/presence/([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})\.lock$"),
    resume_argv: Some("--conversation {session}"),
    session_store: Some("~/.gemini/antigravity-cli/conversations/{session}.db"),
    session_entries: &[
        "~/.gemini/antigravity-cli/brain/{session}",
        "~/.gemini/antigravity-cli/conversations/{session}.db",
        "~/.gemini/antigravity-cli/conversations/{session}.db-wal",
        "~/.gemini/antigravity-cli/conversations/{session}.db-shm",
        "~/.gemini/antigravity-cli/annotations/{session}.pbtxt",
    ],
    ..FOLD_PORT_BASE
};
static AGY_MCP: McpSource = McpSource {
    files: &["~/.gemini/config/mcp_config.json", "~/.gemini/config/plugins/*/mcp_config.json"], argv: &[], none: None,
};

static CODEX_PORT: FoldPort = FoldPort {
    cv: Some("codex"),
    session_path: Some(r"/rollout-[^/]+-([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})\.jsonl$"),
    resume_argv: Some("resume {session}"),
    ..FOLD_PORT_BASE
};
static CODEX_MCP: McpSource = McpSource { files: &[], argv: &["codex", "mcp", "list"], none: None };

static DEVIN_METERS: &[Meter] = &[
    Meter { id: "paid", kind: "monthly", counts: "usd", window_mins: None, source: None, limit: None },
    Meter { id: "free-model", kind: "other", counts: "opaque", window_mins: None, source: None, limit: None },
];
static DEVIN_PORT: FoldPort = FoldPort {
    cv: Some("devin"), resume: Some("/resume {session}"), resume_argv: Some("-r {session}"),
    cv_thinking: Some("native"), writer: Some("devin"), ..FOLD_PORT_BASE
};
static DEVIN_MCP: McpSource = McpSource { files: &[], argv: &["devin", "mcp", "list"], none: None };

static OPENCODE_PORT: FoldPort = FoldPort {
    resume_argv: Some("--session {session}"), resume_types_first_turn: true,
    // opencode2's id is chosen at launch and no hook reports it: fleet mints one so the record can name it.
    mint_session: Some("ses_{id}"),
    ..FOLD_PORT_BASE
};
const OPENCODE_TURN_END: &str = r"^\s*[A-Z][\w-]* · [^·]+ ·(?:\s*\d|\s*$|\s{2,})";
/// OpenCode's input box (its `┃` rows and the `╹` edge under them) and, as the screen's last row, its folder: the
/// place its spinner and `esc interrupt` take while a turn runs or is tried again. A row that counts running
/// subagents (`↓`) is none.
const OPENCODE_NO_TURN: &str = r"(?:\A|\n) *┃[^\n]*\n *╹(?:[^\n■⬝⋯↓]*\n){0,2}[ ▀]*[/~][^\n■⬝⋯↓]*\Z";

static PI_MCP: McpSource = McpSource {
    files: &[], argv: &[],
    none: Some("pi has no MCP client: pi-local runs it --offline with its recipe's own tools (read, bash, edit, write)"),
};

static CURSOR_PORT: FoldPort = FoldPort {
    cv: Some("cursor"), window: Some(256000),
    session_path: Some(r"\.cursor/chats/[^/]+/([0-9a-fA-F-]{36})/store\.db"),
    session_store: Some("~/.cursor/chats/*/{session}/store.db"),
    resume_argv: Some("--resume {session}"), cv_id_prefix: Some("cli:"), writer: Some("cursor"), ..FOLD_PORT_BASE
};
static CURSOR_MCP: McpSource = McpSource { files: &["~/.cursor/mcp.json", "{worktree}/.cursor/mcp.json"], argv: &[], none: None };

static GROK_METERS: &[Meter] = &[
    Meter { id: "weekly", kind: "weekly", counts: "opaque", window_mins: Some(7 * 24 * 60), source: Some("scripts/orca_seat.py"), limit: None },
];
static GROK_PORT: FoldPort = FoldPort {
    session_path: Some(r"\.grok/agent-host/session-leases/([0-9a-fA-F-]{36})\.lock$"),
    resume_argv: Some("--resume {session}"), ..FOLD_PORT_BASE
};
static GROK_MCP: McpSource = McpSource { files: &["~/.claude.json"], argv: &[], none: None };

pub static FAMILIES: &[Family] = &[
    Family {
        name: "agy", cli: Some("agy"), hooks: Some("gemini-hooks"), acp: true, meters: AGY_METERS,
        port: Some(AGY_PORT), wakes_itself: Some(true), mcp: Some(AGY_MCP), context: Some("agy"),
        first_turn_argv: Some("--prompt-interactive {prompt}"), print_argv: Some("-p {prompt}"), ..FAMILY_BASE
    },
    Family {
        name: "codex", cli: Some("codex"), hooks: Some("codex-hooks"), port: Some(CODEX_PORT),
        wakes_itself: Some(false), mid_turn_input: true, home_env: "CODEX_HOME", exit_text: Some("/exit"),
        mcp: Some(CODEX_MCP), first_turn_argv: Some("{prompt}"), print_argv: Some("exec {prompt}"),
        turn_end: Some(r"^\s*Worked for [0-9hms. ]+"), ..FAMILY_BASE
    },
    Family {
        name: "devin", cli: Some("devin"), hooks: Some("devin-config"), acp: true, meters: DEVIN_METERS,
        port: Some(DEVIN_PORT), wakes_itself: Some(false), mid_turn_input: true, exit_text: Some("/exit"),
        lost_regex: Some(r"Agent connection lost|Devin crashed\. Send a message to attempt recovery"),
        mcp: Some(DEVIN_MCP), context: Some("devin"), first_turn_argv: Some("-- {prompt}"), print_argv: Some("-p -- {prompt}"),
        // Devin 3000.18.13 says so itself where it cuts one.
        rules_file_max: Some(16_384), ..FAMILY_BASE
    },
    Family {
        name: "opencode", cli: Some("opencode"), comms: &["opencode", "opencode2"], hooks: Some("opencode-plugin"), port: Some(OPENCODE_PORT), wakes_itself: Some(false),
        first_turn_argv: Some("--prompt {prompt}"), wall_dialog: Some("Free limit reached"),
        turn_end: Some(OPENCODE_TURN_END), no_turn: Some(OPENCODE_NO_TURN), ..FAMILY_BASE
    },
    Family {
        name: "pi", hooks: Some("claude-settings"), wakes_itself: Some(true), launcher: Some(Launcher::PiLocal),
        home_env: "CLAUDE_CONFIG_DIR", own_session: Some("session/session.jsonl"), exit_text: Some("/quit"),
        mcp: Some(PI_MCP), context: Some("pi"), ..FAMILY_BASE
    },
    Family {
        name: "cursor", cli: Some("cursor"), hooks: Some("claude-settings"), port: Some(CURSOR_PORT),
        mcp: Some(CURSOR_MCP), context: Some("cursor"), first_turn_argv: Some("{prompt}"), ..FAMILY_BASE
    },
    Family {
        name: "grok", cli: Some("grok"), hooks: Some("claude-settings"), meters: GROK_METERS,
        port: Some(GROK_PORT), exit_text: Some("/exit"), mcp: Some(GROK_MCP),
        first_turn_argv: Some("{prompt}"), ..FAMILY_BASE
    },
];

/// The family row whose `name` is `word` (`FAMILIES.get(word)`), or None.
pub fn row_named(word: &str) -> Option<&'static Family> { FAMILIES.iter().find(|row| row.name == word) }

/// Env a family's launch must carry so the process census can read the process.
///
/// cursor-agent 2026.12.10 (`index.js`) turns dumpable off unless
/// `CURSOR_AGENT_ALLOW_PROCESS_INSPECTION` is `1` or `true`. A non-dumpable process
/// makes `/proc/<pid>/environ` unreadable, and the census cannot finish. grok host
/// 2.0.15 names neither that variable nor `PR_SET_DUMPABLE`.
pub fn family_launch_env(family: &Family) -> &'static [(&'static str, &'static str)] {
    match family.name {
        "cursor" => &[("CURSOR_AGENT_ALLOW_PROCESS_INSPECTION", "1")],
        _ => &[],
    }
}

/// The gh config home a Devin start carries when its own XDG config is seat-scoped. Devin's isolation
/// moves XDG_CONFIG_HOME, and gh reads its login below that home; before the isolation the same seat
/// read the user's ordinary `~/.config/gh`, which the lane-push hooks need to prove a private remote.
/// A line that names GH_CONFIG_DIR keeps it; a line that names an absolute HOME scopes gh below that
/// home instead of crossing back to the user's. `user_home` is the launching user's home.
pub fn devin_gh_config_dir(agent_cmd: Option<&str>, user_home: Option<&str>) -> Option<String> {
    let mut home = user_home.filter(|h| h.starts_with('/')).map(str::to_owned);
    let mut line_names_gh = false;
    for (name, value) in agent_cmd.map(launch_env).unwrap_or_default() {
        if name == "GH_CONFIG_DIR" {
            if value.starts_with('/') { return Some(value); }
            line_names_gh = true;
        }
        if name == "HOME" && value.starts_with('/') { home = Some(value); }
    }
    if line_names_gh { return None; }
    let home = home?;
    if home == "/" { Some("/.config/gh".to_owned()) } else { Some(format!("{home}/.config/gh")) }
}

/// The `NAME=value` words a launch line sets before its command, in order: its last `&&`/`||`/`;` segment shell-split,
/// `exec` and `env` (with its flags; `-u` takes a name) skipped, up to the first word that is no assignment.
pub fn launch_env(agent_cmd: &str) -> Vec<(String, String)> {
    let segment = split_segment(agent_cmd).trim();
    let tokens = split_words(segment).unwrap_or_else(|_| segment.split_whitespace().map(str::to_owned).collect());
    let (mut out, mut i) = (Vec::new(), 0);
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "exec" { i += 1; continue; }
        if tok == "env" {
            i += 1;
            while i < tokens.len() && tokens[i].starts_with('-') {
                if tokens[i] == "-u" { i += 2; } else { i += 1; }
            }
            continue;
        }
        if !is_env_assign(tok) { break; }
        if let Some((name, value)) = tok.split_once('=') { out.push((name.to_owned(), value.to_owned())); }
        i += 1;
    }
    out
}

/// The transport row for a harness (`TRANSPORTS.get(harness)`), or None.
pub fn transport(harness: &str) -> Option<&'static Family> { TRANSPORTS.iter().find(|row| row.harness == harness) }

/// The `agent_cmd` segment is split on `&&`, `||` or `;` (last segment), then shell-split; `exec`,
/// `env` and leading `NAME=value` words are skipped and the first real token's basename is returned
/// unless it is a shell/wrapper comm.
pub fn vendor_comm(record: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    // Each key in turn, as census::vendor_comm read them: a present but null, empty or blank "process" falls through to
    // "cli" (an .or_else on the key's presence would stop at it and never read "cli").
    for key in ["process", "cli"] {
        if let Some(text) = record.get(key).and_then(serde_json::Value::as_str) {
            if !text.trim().is_empty() { return Some(text.trim().to_owned()); }
        }
    }
    let cmd = record.get("agent_cmd")?.as_str()?;
    if cmd.trim().is_empty() { return None; }
    // `re.split(r"&&|\|\||;", cmd)[-1].strip()` — last segment only.
    let segment = split_segment(cmd);
    let segment = segment.trim();
    if segment.is_empty() { return None; }
    let tokens = match split_words(segment) {
        Ok(words) => words,
        Err(_) => segment.split_whitespace().map(str::to_owned).collect(),
    };
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        if tok == "exec" {
            i += 1;
            continue;
        }
        if tok == "env" {
            i += 1;
            while i < tokens.len()
                && (tokens[i].starts_with('-') || is_env_assign(&tokens[i]))
            {
                if tokens[i] == "-u" && i + 1 < tokens.len() {
                    i += 2;
                } else { i += 1; }
            }
            continue;
        }
        if is_env_assign(tok) {
            i += 1;
            continue;
        }
        let base = basename(tok);
        if !base.is_empty() && !SHELL_COMMS.contains(&base.as_str()) { return Some(base); }
        return None;
    }
    None
}

/// The program a pane's shell line runs last, as its word stands there. None when that word is not plain to read: the line
/// sets its own PATH, the word is a shell, a wrapper, a relative path or one the shell still expands, or the line has
/// several commands and none of them is an `exec`. Read from the front: the agent comes before the seat's first turn, which
/// is one quoted word and may be anything, a separator too. The word is only looked up, never rewritten, so it answers for
/// the pane as far as the pane's shell has the same PATH.
fn shell_line_program(line: &str) -> Option<String> {
    let words = split_words(line).ok()?;
    if words.iter().any(|w| w.starts_with("PATH=")) { return None; }
    let commands: Vec<&[String]> = words.split(|w| matches!(w.as_str(), "&&" | "||" | ";")).collect();
    let agent = match commands.iter().find(|c| c.first().is_some_and(|w| w == "exec")) {
        Some(command) => command,
        None if commands.len() == 1 => commands[0],
        None => return None,
    };
    let mut at = 0;
    while let Some(word) = agent.get(at) {
        match word.as_str() {
            "exec" => at += 1,
            "env" => {
                at += 1;
                while agent.get(at).is_some_and(|w| w.starts_with('-')) { at += if agent[at] == "-u" { 2 } else { 1 }; }
            }
            w if is_env_assign(w) => at += 1,
            w => {
                let plain = w.starts_with('/') || !w.contains('/');
                let literal = !w.is_empty() && !w.contains(['$', '`', '~', ';', '&', '|', '(', '*', '?']);
                return (plain && literal && !SHELL_COMMS.contains(&basename(w).as_str())).then(|| w.to_owned());
            }
        }
    }
    None
}

fn is_env_assign(word: &str) -> bool {
    let bytes = word.as_bytes();
    if bytes.is_empty() || !(bytes[0].is_ascii_alphabetic() || bytes[0] == b'_') { return false; }
    let mut i = 1;
    while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') { i += 1; }
    i < bytes.len() && bytes[i] == b'='
}

/// `os.path.basename` for a POSIX path.
fn basename(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    if trimmed.is_empty() { return "/".to_owned(); }
    match trimmed.rsplit_once('/') {
        Some((_, tail)) => tail.to_owned(),
        None => trimmed.to_owned(),
    }
}

fn split_segment(cmd: &str) -> &str {
    let bytes = cmd.as_bytes();
    let mut last = 0;
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b';' && !is_escaped(cmd, i) {
            last = i + 1;
        } else if (bytes[i] == b'&' || bytes[i] == b'|')
            && i + 1 < bytes.len()
            && bytes[i + 1] == bytes[i]
            && !is_escaped(cmd, i)
        {
            last = i + 2;
            i += 1;
        }
        i += 1;
    }
    &cmd[last..]
}

pub fn program_row(record: &serde_json::Map<String, serde_json::Value>) -> Option<&'static Family> {
    let harness = record.get("harness").and_then(|v| v.as_str());
    let agent_cmd = record.get("agent_cmd").and_then(|v| v.as_str());

    let fits = |row: Option<&'static Family>| -> bool {
        match row {
            None => false,
            Some(row) => { (harness.is_none() || harness == Some(row.harness)) && row.launches(agent_cmd) }
        }
    };

    for key in ["cli", "family"] {
        if let Some(word) = record.get(key).and_then(|v| v.as_str()) {
            if !word.is_empty() {
                if let Some(row) = row_named(word) {
                    if fits(Some(row)) { return Some(row); }
                }
            }
        }
    }

    if harness.unwrap_or(VENDOR_CLI) == VENDOR_CLI {
        let comm = vendor_comm(record).map(|c| basename(&c));
        for row in FAMILIES {
            let comm_hit = comm
                .as_deref()
                .map(|c| row.cli == Some(c) || row.comms.contains(&c))
                .unwrap_or(false);
            if fits(Some(row)) && (comm_hit || row.launcher.is_some()) { return Some(row); }
        }
    }

    for key in ["model", "upstream_model"] {
        if let Some(model) = record.get(key).and_then(|v| v.as_str()) {
            if model.is_empty() { continue; }
            for row in FAMILIES {
                if row.models.contains(&model) && (harness.is_none() || harness == Some(row.harness)) { return Some(row); }
            }
        }
    }

    if let Some(row) = harness.and_then(transport) { return Some(row); }
    if record.get("cli").is_some() { return transport(VENDOR_CLI); }
    None
}

/// A hookless seat is a KNOWN state, not an unreadable one: it is alive and simply has no self-wake.
/// A harness whose turn source is its hooks is hooked; a vendor-cli seat is hooked when the family row
/// serving its record runs fleet's hooks and wakes itself (`Family::hookless`: agy, pi).
pub fn hookless(harness: &str, record: Option<&serde_json::Map<String, serde_json::Value>>) -> bool {
    if turn_source(harness) != TURN_DRIVER { return false; }
    match family_row(harness, record) {
        None => true,
        Some(row) => row.hookless(),
    }
}

/// The family row that serves a record of this harness, with `harness` forced to the word asked for.
fn family_row(harness: &str, record: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<&'static Family> {
    let mut owned = serde_json::Map::new();
    if let Some(record) = record { owned = record.clone(); }
    owned.insert("harness".to_owned(), serde_json::Value::String(harness.to_owned()));
    program_row(&owned)
}

/// The hook host fleet writes for a seat of this family (`Family::hooks`): the file its hook entries are rendered into at
/// the seat's start (`devin-config`, `gemini-hooks`, `claude-settings`, `opencode-plugin`, ...). None when no row serves
/// the record, or the row names no hook host: a CLI fleet writes no hooks for.
///
/// This is NOT [`hookless`], which answers the other question — whether only a pane line can WAKE the seat. A row that
/// names a hook host but does not wake itself (devin, grok: `wakes_itself` not `Some(true)`) is hookless for the wake and
/// still carries a hook host, so a reader that says "no hook host" from [`hookless`] names a fault that is none.
pub fn hook_host(harness: &str, record: Option<&serde_json::Map<String, serde_json::Value>>) -> Option<&'static str> {
    family_row(harness, record).and_then(|row| row.hooks)
}

/// The names a seat's beacon recipe (`beacons.arm_recipes`, [`crate::wake::waiters::beacon_arm`]) is looked up by, most
/// specific first: its harness with its role for a lead or an expert (`claude-native/lead`), its family's (`agy`, `morph-kimi`, `claude-native`), then its harness (`vendor-cli`, `claude-proxy`).
pub fn arm_names(record: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let mut names: Vec<String> = program_row(record).map(|f| f.name).filter(|n| !n.is_empty()).map(str::to_owned).into_iter().collect();
    if let Some(harness) = record.get("harness").and_then(serde_json::Value::as_str).filter(|h| !h.is_empty()) {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(harness)) {
            names.push(harness.to_owned());
        }
        if let Some(role) = crate::keycheck::role_word(record).filter(|r| matches!(r.as_str(), "lead" | "expert")) {
            names.insert(0, format!("{harness}/{role}"));
        }
    }
    names
}

pub fn resume_port(record: &serde_json::Map<String, serde_json::Value>) -> Option<FoldPort> {
    program_row(record).and_then(|f| f.port).filter(|p| p.resume_argv.is_some())
}

fn scan_literal_word(s: &str) -> Option<(&str, &str)> {
    let (b, mut i) = (s.as_bytes(), 0);
    while i < b.len() {
        match b[i] {
            b'\'' => {
                i += 1;
                while i < b.len() && b[i] != b'\'' { if b[i] == 0 { return None; } i += 1; }
                if i >= b.len() { return None; }
                i += 1;
            }
            b'"' => {
                i += 1;
                while i < b.len() && b[i] != b'"' { if matches!(b[i], b'$' | b'`' | b'\\' | 0) { return None; } i += 1; }
                if i >= b.len() { return None; }
                i += 1;
            }
            c if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.' | b'/' | b':' | b'=' | b'+' | b'@' | b'%' | b',') => i += 1,
            _ => break,
        }
    }
    (i > 0).then(|| (&s[..i], &s[i..]))
}

pub fn local_store_home(start: &Start, cli: Option<&str>) -> Option<String> {
    let cli = cli.filter(|s| !s.is_empty())?;
    if !matches!(start.node.as_deref(), None | Some("" | "hub" | "local")) || start.argv.len() != 3 || start.argv[0] != "/bin/sh" || start.argv[1] != "-c" {
        return None;
    }
    let mut rest = start.argv[2].trim_matches([' ', '\t']);
    if let Some(after_cd) = rest.strip_prefix("cd").filter(|s| s.starts_with([' ', '\t'])) {
        let (_, after_dir) = scan_literal_word(after_cd.trim_start_matches([' ', '\t']))?;
        let after_ws = after_dir.trim_start_matches([' ', '\t']);
        if after_ws.len() == after_dir.len() { return None; }
        let after_and = after_ws.strip_prefix("&&")?;
        let next = after_and.trim_start_matches([' ', '\t']);
        if next.len() == after_and.len() { return None; }
        rest = next;
    }
    let mut raw_words = Vec::new();
    while !rest.is_empty() {
        let (word, tail) = scan_literal_word(rest)?;
        raw_words.push(word);
        if tail.is_empty() { break; }
        let next = tail.trim_start_matches([' ', '\t']);
        if next.len() == tail.len() { return None; }
        rest = next;
    }
    let mut idx = 0;
    if raw_words.get(idx).copied() == Some("exec") {
        idx += 1;
        if raw_words.get(idx).copied() != Some("env") { return None; }
    }
    let via_env = raw_words.get(idx).copied() == Some("env");
    if via_env { idx += 1; }
    let mut user: Option<String> = None;
    while let Some(&word) = raw_words.get(idx) {
        let Some((name, _)) = word.split_once('=') else { break; };
        let ok_name = name.bytes().next().is_some_and(|c| c.is_ascii_alphabetic() || c == b'_') && name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_');
        if !ok_name { break; }
        if name == "HOME" {
            if user.is_some() { return None; }
            user = Some(split_words(word).ok()?.first()?.split_once('=')?.1.to_owned());
        }
        idx += 1;
    }
    if !via_env && raw_words.get(idx).copied() == Some("exec") { idx += 1; }
    let bin_parts = split_words(raw_words.get(idx).copied()?).ok()?;
    let bin = bin_parts.first()?;
    let bin_ok = bin == cli || (bin.starts_with('/') && std::path::Path::new(bin).file_name().and_then(|n| n.to_str()) == Some(cli));
    let home = user.filter(|u| u.starts_with('/') && !u.contains('\0'))?;
    bin_ok.then_some(home)
}

pub fn stored_session(record: &serde_json::Map<String, serde_json::Value>, start: &Start) -> Option<bool> {
    let pattern = resume_port(record)?.session_store?;
    let session = start.session.as_deref().filter(|s| !s.is_empty() && !matches!(*s, "." | "..") && !s.contains(['/', '\0']))?;
    let replaced = pattern.replace("{session}", session);
    let full = if let Some(tail) = replaced.strip_prefix("~/") {
        std::path::PathBuf::from(local_store_home(start, program_row(record).and_then(|f| f.cli))?).join(tail)
    } else if replaced.starts_with('/') { std::path::PathBuf::from(replaced) } else { return None; };
    let (parent, want) = (full.parent()?, full.file_name()?);
    for entry in std::fs::read_dir(parent).ok()? {
        if entry.ok()?.file_name() == want { return Some(true); }
    }
    Some(false)
}

fn pi_launch_paths(agent_cmd: &str) -> Option<(Option<String>, Option<String>)> {
    let words = split_words(agent_cmd).ok()?;
    let at = (0..words.len().saturating_sub(1)).find(|&i| std::path::Path::new(&words[i]).file_name().is_some_and(|n| n == "pi_local.py") && words[i + 1] == "seat")?;
    let abs = |p: &str| (p.starts_with('/') && !p.contains('\0')).then(|| p.to_owned());
    let (mut cfg, mut positional, mut i) = (None, Vec::new(), at + 2);
    while i < words.len() && positional.len() < 2 {
        let word = words[i].as_str();
        if let Some(val) = word.strip_prefix("--config-dir=") { cfg = abs(val); i += 1; }
        else if word == "--config-dir" && i + 1 < words.len() { cfg = abs(&words[i + 1]); i += 2; }
        else if word.starts_with("--pi=") { i += 1; }
        else if word == "--pi" && i + 1 < words.len() { i += 2; }
        else { positional.push(word); i += 1; }
    }
    let run = positional.get(1).filter(|_| positional.len() == 2).and_then(|p| abs(p));
    Some((cfg, run))
}

fn pi_dirs(record: &serde_json::Map<String, serde_json::Value>) -> Option<(Option<String>, Option<String>)> {
    if record.get("harness").and_then(serde_json::Value::as_str) != Some(VENDOR_CLI) { return None; }
    if program_row(record).and_then(|f| f.launcher) != Some(Launcher::PiLocal) { return None; }
    record.get("agent_cmd").and_then(serde_json::Value::as_str).and_then(pi_launch_paths)
}

/// The launcher's DIR holds both the session and the turn ledger; it need not be `<seat>/pi`.
pub fn pi_run_dir(record: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    pi_dirs(record).and_then(|(_, run)| run)
}

pub fn pi_config_dir(record: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    pi_dirs(record).and_then(|(cfg, _)| cfg)
}

/// The session file a seat's launcher keeps and resumes (`Family::own_session`, a pi seat), or why its launch line names
/// none; None for every other seat, which keeps no such file.
pub fn own_session_file(record: &serde_json::Map<String, serde_json::Value>) -> Option<Result<std::path::PathBuf, String>> {
    if record.get("harness").and_then(serde_json::Value::as_str) != Some(VENDOR_CLI) { return None; }
    let (kept, Launcher::PiLocal) = program_row(record).and_then(|f| Some((f.own_session?, f.launcher?)))?;
    let run_dir = record.get("agent_cmd").and_then(serde_json::Value::as_str).and_then(pi_launch_paths).and_then(|(_, run)| run);
    Some(run_dir.map(|dir| std::path::Path::new(&dir).join(kept))
        .ok_or_else(|| "its launch command names no run dir, so the session its launcher resumes is unknown".to_owned()))
}

/// Whether the store a family keeps its sessions in holds `session`: `store` is its `FoldPort::session_store`, whose one
/// `*` stands for any folder. The store is under the HOME the seat's launch line names, else this front's own; a session
/// found in neither is absent only under a HOME the line names, since a start may be given another.
pub fn store_holds(record: &serde_json::Map<String, serde_json::Value>, store: &str, session: &str) -> Result<bool, String> {
    if matches!(session, "" | "." | "..") || session.contains(['/', '\0']) { return Err(format!("{session:?} names no session file")); }
    let named = record.get("agent_cmd").and_then(serde_json::Value::as_str).and_then(|c| crate::devinstore::launch_env(c).remove("HOME"));
    let home = named.clone().or_else(|| std::env::var("HOME").ok()).filter(|h| h.starts_with('/')).ok_or("its launch names no absolute HOME")?;
    let path = std::path::Path::new(&home).join(store.trim_start_matches("~/").replace("{session}", session));
    let absent = |e: &std::io::Error| matches!(e.kind(), std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory);
    let places = match path.to_string_lossy().split_once("/*/") {
        None => vec![path.clone()],
        Some((dir, rest)) => match std::fs::read_dir(dir).and_then(Iterator::collect::<std::io::Result<Vec<_>>>) {
            Ok(entries) => entries.iter().map(|e| e.path().join(rest)).collect(),
            Err(e) if absent(&e) => Vec::new(),
            Err(e) => return Err(format!("{dir} does not list ({:?})", e.kind())),
        },
    };
    for place in places {
        match std::fs::metadata(&place) {
            Ok(_) => return Ok(true),
            Err(e) if absent(&e) => {}
            Err(e) => return Err(format!("{} does not read ({:?})", place.display(), e.kind())),
        }
    }
    if named.is_some() { Ok(false) } else { Err(format!("it is not under {home}, and its launch line names no HOME")) }
}

pub fn own_session(record: &serde_json::Map<String, serde_json::Value>) -> (Option<String>, Option<String>) {
    use std::io::{BufRead, Read};
    let path = match own_session_file(record) {
        None => return (None, None),
        Some(Err(why)) => return (None, Some(why)),
        Some(Ok(path)) => path,
    };
    let mut head = String::new();
    let opened = std::fs::File::open(&path); // fail-open-allow: follows pisession's link by design; an error refuses the resume
    if let Err(err) = opened.and_then(|f| std::io::BufReader::new(f.take(1 << 20)).read_line(&mut head)) {
        return (None, Some(format!("its launcher's session file {} does not read ({:?})", path.display(), err.kind())));
    }
    let header = fleetd_infra::json::decode::<serde_json::Value>(head.trim_end().as_bytes()).ok();
    let session = header.as_ref().filter(|h| h.get("type").and_then(serde_json::Value::as_str) == Some("session"))
        .and_then(|h| h.get("id")).and_then(serde_json::Value::as_str).map(str::trim).filter(|s| !s.is_empty());
    match session {
        Some(s) => (Some(s.to_owned()), None),
        None => (None, Some(format!("its launcher's session file {} names no session in its header", path.display()))),
    }
}

fn is_escaped(text: &str, at: usize) -> bool {
    let bytes = text.as_bytes();
    let mut run = 0;
    while at > run && bytes[at - run - 1] == b'\\' { run += 1; }
    run % 2 == 1
}

pub fn split_words(text: &str) -> Result<Vec<String>, String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if matches!(c, ' ' | '\t' | '\r' | '\n') {
            if in_token {
                out.push(std::mem::take(&mut cur));
                in_token = false;
            }
            i += 1;
            continue;
        }
        if c == '\\' {
            if i + 1 < chars.len() {
                let next = chars[i + 1];
                if next == '\n' {
                    i += 2;
                    continue;
                }
                cur.push(next);
                in_token = true;
                i += 2;
                continue;
            }
            return Err("No escaped character".to_owned());
        }
        if c == '\'' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != '\'' {
                cur.push(chars[j]);
                j += 1;
            }
            if j >= chars.len() { return Err("No closing quotation".to_owned()); }
            in_token = true;
            i = j + 1;
            continue;
        }
        if c == '"' {
            let mut j = i + 1;
            let mut closed = false;
            while j < chars.len() {
                if chars[j] == '"' {
                    closed = true;
                    break;
                }
                if chars[j] == '\\' && j + 1 < chars.len() {
                    let next = chars[j + 1];
                    if next == '\n' {
                        j += 2;
                        continue;
                    }
                    if matches!(next, '"' | '\\' | '$' | '`') {
                        cur.push(next);
                        j += 2;
                        continue;
                    }
                }
                cur.push(chars[j]);
                j += 1;
            }
            if !closed { return Err("No closing quotation".to_owned()); }
            in_token = true;
            i = j + 1;
            continue;
        }
        cur.push(c);
        in_token = true;
        i += 1;
    }
    if in_token { out.push(cur); }
    Ok(out)
}

pub use fleetd_infra::{glob::fnmatch_case, shell::quote};

pub fn join(words: &[String]) -> String { words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ") }


#[derive(Debug, Clone, Default, PartialEq)]
pub struct Start {
    /// The argv the pane runs.
    pub argv: Vec<String>,
    /// The env the line sets.
    pub env: std::collections::BTreeMap<String, String>,
    /// The working directory.
    pub cwd: String,
    /// The pane title.
    pub title: String,
    /// Actual recipe continuity, not the register's prior session.
    pub session: Option<String>,
    /// The id fleet minted for this start from its family row's shape, which the line carries and the record must
    /// name; None: nothing was minted (a resume's recorded id, or a family with no shape).
    pub minted: Option<String>,
    /// The node this start is pinned to.
    pub node: Option<String>,
    /// What the launching shell must not hand the seat (`seats.launch_unset` over `STRIPPED`).
    pub unset: Vec<String>,
    /// The seat's own PATH directory, ahead of the caller's PATH.
    pub path_prefix: Option<String>,
    /// The seat's project's pane folder.
    pub folder: Option<String>,
    /// The env names the family's `seat.env` words set (names only, never values).
    pub overlay: Vec<String>,
    /// (name, value) pairs a pane's line puts AHEAD of the shell's own value (`NAME=value:"$NAME"`).
    pub prepend: Vec<(String, String)>,
    /// The prompt argv carries for the harness to run at once.
    pub first_turn: Option<String>,
    /// The first turn typed into the new pane once its process reads between turns, for a family whose argv carries none
    /// (a pi seat, a generic vendor CLI: `Family::first_turn_argv` None); never also on argv.
    pub typed_turn: Option<String>,
    /// The part of that turn that lists the seat's cut helpers (crate::helperdoor), as read when the start was built.
    pub helpers: Option<String>,
    /// Why this start runs in another permission mode than the fleet's own word (start/permission.rs), for its answer and log.
    pub mode_said: Option<String>,
    /// The line runs in `dontAsk` with fleet's own rule list, which the MCP projection may add its browser's rules to.
    pub own_rules: bool,
    /// The selector in the actual command after any one-off override.
    pub antigravity_model: Option<String>,
    /// A headless Claude helper that takes its order as its second prompt ([`Start::order_second`]).
    pub order_second: bool,
}

/// Under a window of this many tokens Claude Code makes no compaction summary ahead of time.
pub const SUMMARY_AHEAD_WINDOW: i64 = 200_000;
/// What Claude Code says when `--max-turns` ended a run; the session is kept and can be resumed.
const TURNS_SPENT: &str = "Reached max turns";
/// The prompt before a headless helper's order.
pub const BEFORE_ORDER: &str = "Your order comes with the next message. Answer this one with the single word: ready. Run nothing.";

/// POSIX portable environment variable name (`[A-Za-z_][A-Za-z0-9_]*`), shared by shell launch
/// lines, in-place exec specs, and adopted record env/unset filters.
pub fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl Start {
    /// The first turn with `now` for its list of cut helpers, in the place of the one it was built with (after its own words
    /// when it was built with none). A start is built before the process it follows is stopped, and that process starts and
    /// ends helpers until then.
    pub(crate) fn set_helpers(&mut self, now: Option<String>) {
        let turn = self.first_turn.as_ref().or(self.typed_turn.as_ref());
        let next = match (turn, &self.helpers, &now) {
            (Some(turn), Some(was), Some(now)) => turn.replacen(was, now, 1),
            (Some(turn), Some(was), None) => turn.replacen(&format!("\n\n{was}"), "", 1),
            (Some(turn), None, Some(now)) => format!("{turn}\n\n{now}"),
            _ => return,
        };
        self.helpers = now;
        self.set_turn(next);
    }

    /// Adds a paragraph to the first turn this start carries, wherever it rides; a start with none is left as it is.
    pub(crate) fn add_to_turn(&mut self, text: &str) {
        let Some(turn) = self.first_turn.as_ref().or(self.typed_turn.as_ref()) else { return };
        let next = format!("{turn}\n\n{text}");
        self.set_turn(next);
    }

    pub(crate) fn append_line_to_turn(&mut self, text: &str) {
        let Some(turn) = self.first_turn.as_ref().or(self.typed_turn.as_ref()) else { return };
        let next = format!("{turn} {text}");
        self.set_turn(next);
    }

    /// The one place a built start's turn is replaced: typed later, one word of the argv, or quoted inside the shell line of
    /// a start that goes through one.
    fn set_turn(&mut self, new: String) {
        let Some(old) = self.first_turn.clone() else { self.typed_turn = Some(new); return };
        for word in self.argv.iter_mut().rev() {
            if *word == old { word.clone_from(&new); } else if let Some(at) = word.rfind(&quote(&old)) { word.replace_range(at..at + quote(&old).len(), &quote(&new)); } else { continue }
            self.first_turn = Some(new);
            return;
        }
    }

    /// Resolve the pane's argv[0] before it is created, and carry the result on the line. Orca and tmux can inherit a
    /// different shell PATH than the service that checked the binary. Pin just this word so the pane runs the program
    /// checked here, without changing PATH for that program's children.
    pub(crate) fn pin_pane_program(&mut self, host_path: Option<&std::ffi::OsStr>) -> Result<(), String> {
        use std::ffi::{OsStr, OsString};
        let program = self.argv.first_mut().ok_or("the start names no program; no session was started")?;
        // Match the pane line's assignment order: a prefix uses the shell base, not the earlier env assignment.
        let prefix = self.path_prefix.as_deref().or_else(|| self.prepend.iter().rev()
            .find(|(name, _)| name == "PATH").map(|(_, value)| value.as_str()));
        let path = if let Some(prefix) = prefix {
            let mut path = OsString::from(prefix);
            path.push(":");
            path.push(host_path.unwrap_or_else(|| OsStr::new("")));
            path
        } else if let Some(path) = self.env.get("PATH") {
            OsString::from(path)
        } else {
            // The Linux execvp search default when PATH is unset (`getconf PATH`), not an empty PATH.
            let inherited = (!self.unset.iter().any(|name| name == "PATH")).then_some(host_path).flatten();
            inherited.unwrap_or_else(|| OsStr::new("/bin:/usr/bin")).to_owned()
        };
        let cwd = std::path::Path::new(&self.cwd);
        let found = |program: &str| executable_on_path(program, &path, cwd)
            .and_then(|path| path.into_os_string().into_string().ok())
            .ok_or_else(|| format!("{program:?} is not installed or is not executable on the start's PATH. Install it on the pane host, add its directory to the Fleet service's PATH, or configure the seat with its executable path; no session was started"));
        *program = found(program)?;
        // A start that goes through a shell names the agent further on: a missing one ends the pane at once, after the
        // start said it had started.
        if self.argv.len() < 3 || basename(&self.argv[0]) != "sh" || self.argv[1] != "-c" { return Ok(()); }
        if self.argv[2] == crate::proxytriple::TOKEN_EXEC {
            if let Some(agent) = self.argv.get_mut(4) { *agent = found(agent)?; }
        } else if let Some(agent) = shell_line_program(&self.argv[2]) {
            found(&agent)?;
        }
        Ok(())
    }

    /// Insert or update an env var on this start, propagating it inside an OS-user launcher wrapper
    /// (`<launcher> -n -u <user> -- env -i ...`) when present so post-build helper markers cross the boundary.
    pub fn propagate_env(&mut self, key: String, value: String) {
        if !valid_env_name(&key) {
            return;
        }
        self.env.insert(key.clone(), value.clone());
        if self.argv.len() >= 10
            && self.argv[1] == "-n"
            && self.argv[2] == "-u"
            && self.argv[4] == "--"
            && self.argv[6] == "seat-exec"
        {
            if matches!(key.as_str(), "HOME" | "USER" | "LOGNAME") {
                return;
            }
            let prefix = format!("{key}=");
            let entry = format!("{key}={value}");
            let mut pos = 7;
            while pos < self.argv.len() {
                match self.argv[pos].as_str() {
                    "--" => {
                        self.argv.insert(pos, "--env".to_owned());
                        self.argv.insert(pos + 1, entry);
                        return;
                    }
                    "--env" => {
                        if let Some(slot) = self.argv.get_mut(pos + 1) {
                            if slot.starts_with(&prefix) {
                                *slot = entry;
                                return;
                            }
                        }
                        pos += 2;
                    }
                    "--uid" | "--chdir" => pos += 2,
                    _ => return,
                }
            }
            return;
        }
        if self.argv.len() >= 7
            && self.argv[1] == "-n"
            && self.argv[2] == "-u"
            && self.argv[4] == "--"
            && self.argv[5] == "env"
            && self.argv[6] == "-i"
        {
            let prefix = format!("{key}=");
            let entry = format!("{key}={value}");
            let mut pos = 7;
            while pos < self.argv.len() && self.argv[pos].contains('=') && !self.argv[pos].starts_with('/') {
                if self.argv[pos].starts_with(&prefix) {
                    self.argv[pos] = entry;
                    return;
                }
                pos += 1;
            }
            self.argv.insert(pos, entry);
        }
    }

    /// Whether this start wraps its command in an isolated OS-user launcher with an inner `cd`
    /// (`<launcher> -n -u <user> -- env -i K=V... /bin/sh -c ISOLATED_CHDIR_SH sh <dir> <cmd...>`).
    pub fn has_isolated_inner_chdir(&self) -> bool {
        has_isolated_inner_chdir_argv(&self.argv)
    }

    /// Directory the outer daemon or client process should enter before exec/spawning this start.
    /// For an isolated OS-user start whose inner wrapper changes into `self.cwd` after switching UID,
    /// return neutral `"/"` while preserving `self.cwd` as the recorded worktree/home path.
    pub fn outer_cwd(&self) -> &str {
        if self.has_isolated_inner_chdir() && std::path::Path::new(&self.cwd).is_absolute() {
            "/"
        } else {
            &self.cwd
        }
    }

    /// [`Start::mode_said`] as the tail of an answer or log line.
    pub fn mode_note(&self) -> String {
        self.mode_said.as_ref().map(|said| format!("; {said}")).unwrap_or_default()
    }

    pub fn line(&self) -> String {
        let unset = self
            .exec_unset()
            .into_iter()
            .map(|name| format!("-u {name}"))
            .collect::<Vec<_>>()
            .join(" ");
        let mut pairs = self
            .env
            .iter()
            .filter(|(key, _)| valid_env_name(key))
            .map(|(key, value)| format!("{key}={}", quote(value)))
            .collect::<Vec<_>>()
            .join(" ");
        for (name, value) in &self.prepend {
            if !valid_env_name(name) {
                continue;
            }
            pairs.push_str(&format!(" {name}={}:\"${name}\"", quote(value)));
        }
        if let Some(prefix) = &self.path_prefix {
            pairs.push_str(&format!(" PATH={}:\"$PATH\"", quote(prefix)));
        }
        format!("exec env {} {} {}", unset, pairs, join(&self.argv))
    }

    /// The line of a headless helper whose order, argv's last word, is the second prompt of its session. Claude Code
    /// makes a compaction's summary ahead of time only in a session of two prompts, each a turn of its own; a session
    /// of one waits for the whole summary, 54 to 378 s on Qwen. When the first prompt fails, the order starts alone, as
    /// it did before. A Stop hook that holds the first answer is no failure: it spends the one turn, Claude Code exits
    /// 1 with [`TURNS_SPENT`], and the session stands.
    pub fn order_second(&self, session: &str) -> String {
        let mut words = self.clone();
        let Some(order) = words.argv.pop() else { return self.line() };
        let (session, order) = (quote(session), quote(&order));
        format!("order() {{ {} \"$@\"; }}; got=$(order --session-id {session} --max-turns 1 {} 2>&1); ready=$?; printf '%s\\n' \"$got\"; case \"$ready:$got\" in 0:*|*'{TURNS_SPENT}'*) order --resume {session} {order};; esac; order {order}", words.line(), quote(BEFORE_ORDER))
    }

    pub fn exec_env(&self, inherited_path: Option<&str>) -> std::collections::BTreeMap<String, String> {
        let mut env: std::collections::BTreeMap<String, String> = self
            .env
            .iter()
            .filter(|(key, _)| valid_env_name(key))
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
        if let Some(prefix) = &self.path_prefix {
            let merged = match inherited_path {
                Some(path) if !path.is_empty() => format!("{prefix}:{path}"),
                _ => prefix.clone(),
            };
            env.insert("PATH".to_owned(), merged);
        }
        env
    }

    /// The env names an in-place exec unsets, filtered through [`valid_env_name`] identically to
    /// [`Start::line`].
    pub fn exec_unset(&self) -> Vec<String> {
        self.unset
            .iter()
            .filter(|name| valid_env_name(name))
            .cloned()
            .collect()
    }
}

// -- the bwrap sandbox (`sandbox.py`) ---------------------------------------------------------------

pub const SANDBOX_MODE_KEY: &str = "seats.sandbox_mode";
pub const SANDBOX_MODES: &[&str] = &["off", "auto", "bwrap"];
pub const SYSTEM_PATHS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt", "/nix", "/run/systemd/resolve"];
pub const SCRATCH_ENV_KEYS: &[&str] = &["TMPDIR", "CLAUDE_CODE_TMPDIR", "FAB_SCRATCH_DIR", "FAB_CACHE_DIR", "npm_config_cache"];

const STAGE_TMPFS: u8 = 0;
const STAGE_RW: u8 = 1;
const STAGE_RO: u8 = 2;

/// The filesystem facts `build_bwrap_argv` needs.
pub trait Fs {
    /// `os.path.exists`.
    fn exists(&self, path: &str) -> bool;
    /// `os.path.islink`.
    fn is_link(&self, path: &str) -> bool;
    /// `os.readlink`.
    fn read_link(&self, path: &str) -> String;
    /// `os.path.isdir`.
    fn is_dir(&self, path: &str) -> bool;
    /// `os.path.isfile`.
    fn is_file(&self, path: &str) -> bool;
    /// `os.path.realpath`.
    fn real_path(&self, path: &str) -> String;
    /// Read a file's first line (`strip()`ed), or None when it will not read.
    fn first_line(&self, path: &str) -> Option<String>;
    fn list_dir(&self, path: &str) -> Option<Vec<String>>;
}

pub struct RealFs;

impl Fs for RealFs {
    fn exists(&self, path: &str) -> bool { std::path::Path::new(path).exists() }
    fn is_link(&self, path: &str) -> bool { std::fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink()) }
    fn read_link(&self, path: &str) -> String { std::fs::read_link(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_default() }
    fn is_dir(&self, path: &str) -> bool { std::path::Path::new(path).is_dir() }
    fn is_file(&self, path: &str) -> bool { std::path::Path::new(path).is_file() }
    fn real_path(&self, path: &str) -> String {
        std::fs::canonicalize(path).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| path.to_owned())
    }
    fn first_line(&self, path: &str) -> Option<String> {
        let bytes = crate::wake::read::read_regular(std::path::Path::new(path)).ok()??;
        Some(String::from_utf8_lossy(&bytes).lines().next().unwrap_or("").trim().to_owned())
    }
    fn list_dir(&self, path: &str) -> Option<Vec<String>> {
        let rd = std::fs::read_dir(path).ok()?;
        Some(rd.filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned())).collect())
    }
}

/// `shutil.which(name)` over this process's PATH, for the sandbox runner.
pub fn which_on_path(name: &str) -> Option<String> {
    let path = std::env::var_os("PATH")?;
    executable_on_path(name, &path, &std::env::current_dir().ok()?).map(|p| p.to_string_lossy().into_owned())
}

/// Search at the command's cwd, not the front's.
pub fn executable_on_path(name: &str, path: &std::ffi::OsStr, cwd: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let executable = |p: &std::path::Path| {
        std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    };
    let cwd = std::path::absolute(cwd).ok()?;
    if name.is_empty() { return None; }
    if name.contains('/') {
        let p = cwd.join(name);
        return executable(&p).then_some(p);
    }
    std::env::split_paths(path).map(|dir| cwd.join(dir).join(name)).find(|p| executable(p))
}

pub fn norm(path: &str) -> Option<String> {
    if path.is_empty() { return None; }
    let expanded = if path == "~" {
        std::env::var("HOME").unwrap_or_else(|_| path.to_owned())
    } else if let Some(rest) = path.strip_prefix("~/") {
        match std::env::var("HOME") {
            Ok(home) => format!("{home}/{rest}"),
            Err(_) => path.to_owned(),
        }
    } else {
        path.to_owned()
    };
    if expanded.is_empty() { return None; }
    Some(absolute_normpath(&expanded))
}

/// `os.path.normpath(os.path.abspath(p))` for a POSIX path.
use crate::pytext::abs_normpath as absolute_normpath;

/// Why a sandbox mount candidate is a protected system root (itself, or overlapping one), else None.
fn protected_system_root(cand: &str) -> Option<String> {
    if matches!(cand, "/" | "/dev" | "/proc" | "/tmp") {
        return Some(format!("protected system root {cand}"));
    }
    SYSTEM_PATHS.iter().copied().chain(["/dev", "/proc"]).find(|sys| path_overlaps(cand, sys)).map(|sys| format!("overlaps protected system root {sys}"))
}

fn depth(path: &str) -> usize {
    let stripped = path.trim_matches('/');
    if stripped.is_empty() {
        0
    } else { stripped.split('/').count() }
}

pub fn sandbox_mode(settings: &dyn Settings) -> Result<String, SandboxUnavailable> {
    match settings.setting(SANDBOX_MODE_KEY) {
        Lookup::Absent => Ok("off".to_owned()),
        Lookup::Unreadable(why) => Err(SandboxUnavailable(format!("{SANDBOX_MODE_KEY}: {why}"))),
        Lookup::Value(raw) => {
            let text = match &raw {
                serde_json::Value::String(s) => s.clone(),
                serde_json::Value::Null => String::new(),
                other => other.to_string(),
            };
            let mut mode = text.trim().to_lowercase();
            if mode.is_empty() { mode = "off".to_owned(); }
            if !SANDBOX_MODES.contains(&mode.as_str()) {
                let shown = match &raw {
                    serde_json::Value::String(s) => format!("'{s}'"),
                    other => other.to_string(),
                };
                return Err(SandboxUnavailable(format!(
                    "unsupported {SANDBOX_MODE_KEY}={shown} (expected one of {})",
                    SANDBOX_MODES.join(", ")
                )));
            }
            Ok(mode)
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxUnavailable(pub String);

impl std::fmt::Display for SandboxUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

impl std::error::Error for SandboxUnavailable {}

pub fn resolve_bwrap(
    mode: &str,
    platform: &str,
    which: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<String>, SandboxUnavailable> {
    if mode == "off" { return Ok(None); }
    if !platform.starts_with("linux") {
        if mode == "auto" { return Ok(None); }
        return Err(SandboxUnavailable(format!(
            "{SANDBOX_MODE_KEY}={mode} requires Linux namespaces (host platform is {platform})"
        )));
    }
    match which("bwrap") {
        Some(exe) => Ok(Some(exe)),
        None => {
            if mode == "auto" {
                Ok(None)
            } else {
                Err(SandboxUnavailable(format!(
                    "{SANDBOX_MODE_KEY}=bwrap requested, but `bwrap` (bubblewrap) was not found on PATH"
                )))
            }
        }
    }
}

pub fn discover_git_mounts(fs: &dyn Fs, worktree: Option<&str>) -> (Vec<String>, Vec<String>) {
    let mut rw = Vec::new();
    let mut ro = Vec::new();
    let Some(wt) = worktree.and_then(norm) else {
        return (rw, ro);
    };
    let dot_git = format!("{wt}/.git");
    if fs.is_dir(&dot_git) {
        let hooks = format!("{dot_git}/hooks");
        if fs.exists(&hooks) { ro.push(hooks); }
        return (rw, ro);
    }
    if fs.is_file(&dot_git) {
        ro.push(dot_git.clone());
        let Some(first) = fs.first_line(&dot_git) else {
            return (rw, ro);
        };
        let Some(rest) = first.strip_prefix("gitdir:") else {
            return (rw, ro);
        };
        let raw = rest.trim();
        let joined = if raw.starts_with('/') {
            raw.to_owned()
        } else {
            format!("{wt}/{raw}")
        };
        let Some(gitdir) = norm(&joined) else {
            return (rw, ro);
        };
        let mut commondir = gitdir.clone();
        let commondir_file = format!("{gitdir}/commondir");
        if fs.is_file(&commondir_file) {
            if let Some(rel) = fs.first_line(&commondir_file) {
                if !rel.is_empty() {
                    let joined = if rel.starts_with('/') {
                        rel
                    } else {
                        format!("{gitdir}/{rel}")
                    };
                    if let Some(normed) = norm(&joined) { commondir = normed; }
                }
            }
        }
        let mut seen: Vec<String> = Vec::new();
        for meta in [commondir, gitdir] {
            if seen.contains(&meta) { continue; }
            seen.push(meta.clone());
            if fs.is_dir(&meta) {
                rw.push(meta.clone());
                let hooks = format!("{meta}/hooks");
                if fs.exists(&hooks) { ro.push(hooks); }
            }
        }
    }
    (rw, ro)
}

/// The `home` fields `build_bwrap_argv` reads (`sandbox.py` uses `getattr(home, name, None)`).
#[derive(Debug, Clone, Default)]
pub struct SandboxHome {
    /// `home.global_dir`.
    pub global_dir: Option<String>,
    /// `home.state_root`.
    pub state_root: Option<String>,
    /// `home.release_dir`.
    pub release_dir: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct BwrapRequest {
    /// The argv the sandbox wraps.
    pub argv: Vec<String>,
    /// The `bwrap` executable.
    pub bwrap_exe: String,
    /// The seat name.
    pub seat: String,
    /// The seat's worktree.
    pub worktree: Option<String>,
    /// The seat's config home.
    pub config_home: Option<String>,
    /// The env the line sets.
    pub env: std::collections::BTreeMap<String, String>,
    /// The home fields.
    pub home: SandboxHome,
    /// The seat's PATH directory (a read-only bind).
    pub path_prefix: Option<String>,
    /// The proxy dir (its bearer `token` is re-exposed read-only).
    pub proxy_dir: Option<String>,
    /// The user's home (a read-only bind).
    pub user_home: Option<String>,
}

type MountSpec = (u8, &'static str, Option<String>);
type Mounts = std::collections::BTreeMap<String, MountSpec>;

fn add_mount(mounts: &mut Mounts, dest: &str, flag: &'static str, stage: u8, src: Option<&str>) {
    let Some(norm_dest) = norm(dest) else {
        return;
    };
    if matches!(norm_dest.as_str(), "/" | "/dev" | "/proc" | "/tmp") { return; }
    if stage == STAGE_RW
        && mounts
            .get(&norm_dest)
            .is_some_and(|(existing, _, _)| *existing == STAGE_TMPFS || *existing == STAGE_RO)
    {
        return;
    }
    mounts.insert(norm_dest, (stage, flag, src.map(absolute_normpath)));
}

/// True when `path` equals `root` or lies strictly inside `root` (component-boundary safe).
fn path_contains(root: &str, path: &str) -> bool {
    if root == "/" {
        return path.starts_with('/');
    }
    path == root || path.strip_prefix(root).is_some_and(|rest| rest.starts_with('/'))
}

/// True when `a` and `b` are equal, or either is an ancestor of the other.
fn path_overlaps(a: &str, b: &str) -> bool {
    path_contains(a, b) || path_contains(b, a)
}

/// Resolve symlinks along `norm_path`, walking up to the deepest existing ancestor when the leaf
/// does not exist yet so symlinked parents cannot smuggle a protected root.
fn resolve_real(fs: &dyn Fs, norm_path: &str) -> String {
    if fs.exists(norm_path) || fs.is_link(norm_path) {
        let rp = fs.real_path(norm_path);
        return norm(&rp).unwrap_or(rp);
    }
    let mut cur = norm_path;
    let mut tail: Vec<&str> = Vec::new();
    while let Some((parent, name)) = cur.rsplit_once('/') {
        if !name.is_empty() {
            tail.push(name);
        }
        let probe = if parent.is_empty() { "/" } else { parent };
        if fs.exists(probe) || fs.is_link(probe) {
            let base = fs.real_path(probe);
            let base = norm(&base).unwrap_or(base);
            tail.reverse();
            let joined = if base == "/" {
                format!("/{}", tail.join("/"))
            } else {
                format!("{base}/{}", tail.join("/"))
            };
            return norm(&joined).unwrap_or(joined);
        }
        if parent.is_empty() {
            break;
        }
        cur = parent;
    }
    norm_path.to_owned()
}

/// Both the normalized path and its resolved real path (deduplicated) for overlap checks.
fn path_forms(fs: &dyn Fs, norm_path: &str) -> Vec<String> {
    let mut forms = vec![norm_path.to_owned()];
    let real = resolve_real(fs, norm_path);
    if real != norm_path {
        forms.push(real);
    }
    forms
}

/// Protected roots computed ahead of writable mounts so no `--bind` / `--bind-try` can equal,
/// be an ancestor of, or punch through a protected mask/read-only root.
struct ProtectedRoots {
    /// Fleet/secret/read-only roots that NO writable mount may equal, contain, or reside inside.
    disjoint: Vec<String>,
    /// Roots that NO writable mount may equal or contain (`user_home`: children are allowed, the root is not).
    no_contain: Vec<String>,
    /// `state_root` forms (strict children are permitted ONLY for `FLEETD_SOCK`).
    state_roots: Vec<String>,
    /// `global_dir` forms (checked separately for `FLEETD_SOCK`).
    global_roots: Vec<String>,
    /// Strict non-state protected roots (`proxy_dir`, `key_file_parent`, `release_dir`, `path_prefix`).
    strict_non_state: Vec<String>,
}

impl ProtectedRoots {
    fn from_request(fs: &dyn Fs, req: &BwrapRequest) -> Self {
        let mut disjoint = Vec::new();
        let mut no_contain = Vec::new();
        let mut state_roots = Vec::new();
        let mut global_roots = Vec::new();
        let mut strict_non_state = Vec::new();
        let push_uniq = |dst: &mut Vec<String>, paths: Vec<String>| {
            for p in paths {
                if !dst.contains(&p) {
                    dst.push(p);
                }
            }
        };
        if let Some(home) = req.user_home.as_deref().and_then(norm) {
            push_uniq(&mut no_contain, path_forms(fs, &home));
        }
        if let Some(global_dir) = req.home.global_dir.as_deref().and_then(norm) {
            let forms = path_forms(fs, &global_dir);
            push_uniq(&mut global_roots, forms.clone());
            push_uniq(&mut disjoint, forms);
        }
        if let Some(state_root) = req.home.state_root.as_deref().and_then(norm) {
            let forms = path_forms(fs, &state_root);
            push_uniq(&mut state_roots, forms.clone());
            push_uniq(&mut disjoint, forms);
        }
        if let Some(key_file) = req.env.get("FLEETD_KEY_FILE").and_then(|p| norm(p)) {
            if let Some((parent, _)) = key_file.rsplit_once('/') {
                if !parent.is_empty() && parent != "/" {
                    let forms = path_forms(fs, parent);
                    push_uniq(&mut strict_non_state, forms.clone());
                    push_uniq(&mut disjoint, forms);
                }
            }
            let kf_forms = path_forms(fs, &key_file);
            push_uniq(&mut strict_non_state, kf_forms.clone());
            push_uniq(&mut disjoint, kf_forms);
        }
        if let Some(proxy) = req.proxy_dir.as_deref().and_then(norm) {
            let forms = path_forms(fs, &proxy);
            push_uniq(&mut strict_non_state, forms.clone());
            push_uniq(&mut disjoint, forms);
        }
        if let Some(release_dir) = req.home.release_dir.as_deref().and_then(norm) {
            let forms = path_forms(fs, &release_dir);
            push_uniq(&mut strict_non_state, forms.clone());
            push_uniq(&mut disjoint, forms);
        }
        if let Some(prefix) = req.path_prefix.as_deref().and_then(norm) {
            let forms = path_forms(fs, &prefix);
            push_uniq(&mut strict_non_state, forms.clone());
            push_uniq(&mut disjoint, forms);
        }
        Self { disjoint, no_contain, state_roots, global_roots, strict_non_state }
    }

    fn check_writable(
        &self,
        fs: &dyn Fs,
        label: &str,
        norm_path: &str,
        git_ro: &[String],
    ) -> Result<(), SandboxUnavailable> {
        let refuse = |why: String| Err(SandboxUnavailable(format!("refusing writable sandbox mount {label}={norm_path}: {why}")));
        for cand in path_forms(fs, norm_path) {
            if let Some(why) = protected_system_root(&cand) {
                return refuse(why);
            }
            if let Some(root) = self.disjoint.iter().find(|root| path_overlaps(&cand, root)) {
                return refuse(format!("overlaps protected root {root}"));
            }
            if let Some(home) = self.no_contain.iter().find(|home| path_contains(&cand, home)) {
                return refuse(format!("exposes read-only home {home}"));
            }
            if let Some(ro) = git_ro.iter().find(|ro| path_contains(ro, &cand)) {
                return refuse(format!("overlaps read-only git path {ro}"));
            }
        }
        Ok(())
    }

    fn check_socket(&self, fs: &dyn Fs, norm_path: &str) -> Result<(), SandboxUnavailable> {
        let refuse = |why: String| Err(SandboxUnavailable(format!("refusing sandbox socket mount {norm_path}: {why}")));
        for cand in path_forms(fs, norm_path) {
            if let Some(why) = protected_system_root(&cand) {
                return refuse(why);
            }
            if let Some(root) = self.disjoint.iter().find(|root| path_contains(&cand, root)) {
                return refuse(format!("equals or contains protected root {root}"));
            }
            if let Some(home) = self.no_contain.iter().find(|home| path_contains(&cand, home)) {
                return refuse(format!("equals or contains read-only home {home}"));
            }
            if let Some(root) = self.strict_non_state.iter().find(|root| path_overlaps(&cand, root)) {
                return refuse(format!("overlaps protected root {root}"));
            }
            let inside_state = self.state_roots.iter().any(|sr| cand != *sr && path_contains(sr, &cand));
            if let Some(g) = self.global_roots.iter().find(|g| !inside_state && path_overlaps(&cand, g)) {
                return refuse(format!("overlaps protected root {g}"));
            }
        }
        Ok(())
    }
}

pub fn build_bwrap_argv(
    fs: &dyn Fs,
    req: &BwrapRequest,
    socket_for: &dyn Fn(&str) -> Option<String>,
) -> Vec<String> {
    plan_bwrap_argv(fs, req, socket_for, false).unwrap_or_default()
}

/// Fallible counterpart to [`build_bwrap_argv`]: returns [`Err(SandboxUnavailable)`] when any
/// requested writable mount (worktree/launch cwd, git metadata, config_home, scratch env dir, or
/// socket) overlaps a protected root.
pub fn try_build_bwrap_argv(
    fs: &dyn Fs,
    req: &BwrapRequest,
    socket_for: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, SandboxUnavailable> {
    plan_bwrap_argv(fs, req, socket_for, true)
}

fn allow_or_refuse(
    check: Result<(), SandboxUnavailable>,
    fail_on_violation: bool,
) -> Result<bool, SandboxUnavailable> {
    match check {
        Ok(()) => Ok(true),
        Err(err) if fail_on_violation => Err(err),
        Err(_omitted) => Ok(false),
    }
}

fn plan_bwrap_argv(
    fs: &dyn Fs,
    req: &BwrapRequest,
    socket_for: &dyn Fn(&str) -> Option<String>,
    fail_on_violation: bool,
) -> Result<Vec<String>, SandboxUnavailable> {
    let mut cmd: Vec<String> = vec![
        req.bwrap_exe.clone(),
        "--die-with-parent".into(),
        "--unshare-pid".into(),
        "--dev".into(),
        "/dev".into(),
        "--proc".into(),
        "/proc".into(),
        "--tmpfs".into(),
        "/tmp".into(),
    ];
    for sys_path in SYSTEM_PATHS {
        if fs.is_link(sys_path) {
            cmd.push("--symlink".into());
            cmd.push(fs.read_link(sys_path));
            cmd.push((*sys_path).to_owned());
        } else {
            cmd.push("--ro-bind-try".into());
            cmd.push((*sys_path).to_owned());
            cmd.push((*sys_path).to_owned());
        }
    }

    let protected = ProtectedRoots::from_request(fs, req);
    let mut mounts: Mounts = Mounts::new();
    if let Some(home) = req.user_home.as_deref().and_then(norm) {
        add_mount(&mut mounts, &home, "--ro-bind-try", STAGE_RO, Some(&home));
    }
    if let Some(global_dir) = req.home.global_dir.as_deref().and_then(norm) {
        add_mount(&mut mounts, &global_dir, "--tmpfs", STAGE_TMPFS, None);
        if crate::record::valid_name(&req.seat) && !matches!(req.seat.as_str(), "." | "..") {
            let mcp_dir = format!("{global_dir}/{}/{}", crate::projection::LAUNCHES_DIR, req.seat);
            add_mount(&mut mounts, &mcp_dir, "--ro-bind-try", STAGE_RO, Some(&mcp_dir));
        }
    }
    if let Some(state_root) = req.home.state_root.as_deref().and_then(norm) {
        add_mount(&mut mounts, &state_root, "--tmpfs", STAGE_TMPFS, None);
    }
    if let Some(key_file) = req.env.get("FLEETD_KEY_FILE").and_then(|p| norm(p)) {
        if let Some((parent, _)) = key_file.rsplit_once('/') { add_mount(&mut mounts, parent, "--tmpfs", STAGE_TMPFS, None); }
        add_mount(&mut mounts, &key_file, "--ro-bind", STAGE_RO, Some(&key_file));
    }
    if let Some(proxy) = req.proxy_dir.as_deref().and_then(norm) {
        add_mount(&mut mounts, &proxy, "--tmpfs", STAGE_TMPFS, None);
        let token = format!("{proxy}/token");
        add_mount(&mut mounts, &token, "--ro-bind", STAGE_RO, Some(&token));
    }
    if let Some(release_dir) = req.home.release_dir.as_deref().and_then(norm) {
        add_mount(&mut mounts, &release_dir, "--ro-bind", STAGE_RO, Some(&release_dir));
    }
    if let Some(prefix) = &req.path_prefix { add_mount(&mut mounts, prefix, "--ro-bind", STAGE_RO, Some(prefix)); }

    let mut git_ro_paths: Vec<String> = Vec::new();
    let mut chdir_wt: Option<String> = None;
    if let Some(wt) = req.worktree.as_deref().and_then(norm) {
        if allow_or_refuse(protected.check_writable(fs, "worktree", &wt, &[]), fail_on_violation)? {
            add_mount(&mut mounts, &wt, "--bind", STAGE_RW, Some(&wt));
            chdir_wt = Some(wt.clone());
            let (git_rw, git_ro) = discover_git_mounts(fs, Some(&wt));
            for hooks in &git_ro {
                if let Some(n) = norm(hooks) {
                    git_ro_paths.extend(path_forms(fs, &n));
                }
                add_mount(&mut mounts, hooks, "--ro-bind", STAGE_RO, Some(hooks));
            }
            for meta in &git_rw {
                if allow_or_refuse(protected.check_writable(fs, "gitdir", meta, &[]), fail_on_violation)? {
                    add_mount(&mut mounts, meta, "--bind", STAGE_RW, Some(meta));
                }
            }
        }
    }
    if let Some(config_home) = req.config_home.as_deref().and_then(norm) {
        if allow_or_refuse(
            protected.check_writable(fs, "config_home", &config_home, &git_ro_paths),
            fail_on_violation,
        )? {
            add_mount(&mut mounts, &config_home, "--bind", STAGE_RW, Some(&config_home));
        }
    }
    for scratch_key in SCRATCH_ENV_KEYS {
        if let Some(value) = req.env.get(*scratch_key) {
            if value.starts_with('/') {
                if let Some(norm_val) = norm(value) {
                    if allow_or_refuse(
                        protected.check_writable(fs, scratch_key, &norm_val, &git_ro_paths),
                        fail_on_violation,
                    )? {
                        add_mount(&mut mounts, &norm_val, "--bind-try", STAGE_RW, Some(&norm_val));
                    }
                }
            }
        }
    }

    let sock_path = req
        .env
        .get("FLEETD_SOCK")
        .cloned()
        .or_else(|| socket_for(&req.seat))
        .and_then(|p| norm(&p));
    if let Some(sock) = &sock_path {
        if fs.is_link(sock) {
            let folder = sock.rsplit_once('/').map(|(d, _)| d.to_owned());
            let target_dir = fs
                .real_path(sock)
                .rsplit_once('/')
                .map(|(d, _)| d.to_owned());
            let inside = match (&folder, &target_dir) {
                (Some(folder), Some(target_dir)) => fs.real_path(folder) == *target_dir,
                _ => false,
            };
            match (&folder, inside) {
                (Some(folder), true) => add_mount(&mut mounts, folder, "--ro-bind", STAGE_RO, Some(folder)),
                _ => {
                    if allow_or_refuse(protected.check_socket(fs, sock), fail_on_violation)? {
                        add_mount(&mut mounts, sock, "--bind", STAGE_RW, Some(sock));
                    }
                }
            }
        } else if allow_or_refuse(protected.check_socket(fs, sock), fail_on_violation)? {
            add_mount(&mut mounts, sock, "--bind", STAGE_RW, Some(sock));
        }
    }

    Ok(finish(cmd, mounts, req, chdir_wt))
}

fn finish(mut cmd: Vec<String>, mounts: Mounts, req: &BwrapRequest, chdir_wt: Option<String>) -> Vec<String> {
    let mut ordered: Vec<(&String, &MountSpec)> = mounts.iter().collect();
    ordered.sort_by(|a, b| {
        (depth(a.0), a.1 .0, a.0.as_str()).cmp(&(depth(b.0), b.1 .0, b.0.as_str()))
    });
    for (dest, (_stage, flag, src)) in ordered {
        if *flag == "--tmpfs" {
            cmd.push("--tmpfs".into());
            cmd.push(dest.clone());
        } else {
            cmd.push((*flag).to_owned());
            cmd.push(src.clone().unwrap_or_default());
            cmd.push(dest.clone());
        }
    }
    if let Some(wt) = chdir_wt {
        cmd.push("--chdir".into());
        cmd.push(wt);
    }
    cmd.push("--".into());
    cmd.extend(req.argv.iter().cloned());
    cmd
}

#[allow(clippy::too_many_arguments)]
pub fn wrap_start_argv(
    fs: &dyn Fs,
    settings: &dyn Settings,
    argv: &[String],
    harness: Option<&str>,
    proxy_dir_hint: Option<String>,
    platform: &str,
    which: &dyn Fn(&str) -> Option<String>,
    req_common: &BwrapRequest,
    socket_for: &dyn Fn(&str) -> Option<String>,
) -> Result<Vec<String>, SandboxUnavailable> {
    let mode = sandbox_mode(settings)?;
    let Some(bwrap_exe) = resolve_bwrap(&mode, platform, which)? else {
        return Ok(argv.to_vec());
    };
    let proxy_dir = if harness == Some(CLAUDE_PROXY) {
        proxy_dir_hint
    } else {
        None
    };
    let mut request = req_common.clone();
    request.argv = argv.to_vec();
    request.bwrap_exe = bwrap_exe;
    request.proxy_dir = proxy_dir;
    try_build_bwrap_argv(fs, &request, socket_for)
}

/// Safe fallback PATH inside `env -i` when the start carries no explicit PATH.
pub(crate) const ISOLATED_DEFAULT_PATH: &str = "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin";

/// POSIX shell snippet used inside an isolated OS-user launcher (`wrap_os_user_argv`) to `cd` into the
/// principal's worktree AFTER switching UID (`sh -c ISOLATED_CHDIR_SH sh <dir> <cmd...>`).
pub(crate) const ISOLATED_CHDIR_SH: &str = "cd \"$1\" && shift && exec \"$@\"";

/// Whether `argv` already opens with the isolated inner `cd` wrapper (`["/bin/sh", "-c", ISOLATED_CHDIR_SH, "sh", <dir>, <cmd...>]`).
fn starts_with_isolated_chdir(argv: &[String]) -> bool {
    argv.len() >= 6
        && argv[0] == "/bin/sh"
        && argv[1] == "-c"
        && argv[2] == ISOLATED_CHDIR_SH
        && argv[3] == "sh"
        && !argv[4].is_empty()
}

/// Whether `argv` is an isolated OS-user launcher wrapper that changes directory inside the target principal.
/// Accepts the narrow `fleetd seat-exec ... --chdir <abs> ... -- <cmd>` form and the legacy `env -i ... /bin/sh -c` form.
pub(crate) fn has_isolated_inner_chdir_argv(argv: &[String]) -> bool {
    if argv.len() < 11
        || argv[1] != "-n"
        || argv[2] != "-u"
        || argv[4] != "--"
    {
        return false;
    }
    if argv.get(6).map(String::as_str) == Some("seat-exec") {
        let mut pos = 7;
        let mut has_chdir = false;
        while pos < argv.len() {
            match argv[pos].as_str() {
                "--" => return has_chdir && pos + 1 < argv.len(),
                "--chdir" => {
                    if argv.get(pos + 1).is_some_and(|d| !d.is_empty()) {
                        has_chdir = true;
                        pos += 2;
                    } else {
                        return false;
                    }
                }
                "--uid" | "--env" => {
                    if pos + 1 >= argv.len() {
                        return false;
                    }
                    pos += 2;
                }
                _ => return false,
            }
        }
        return false;
    }
    if argv.len() < 13 || argv[5] != "env" || argv[6] != "-i" {
        return false;
    }
    let mut pos = 7;
    while pos < argv.len() && argv[pos].contains('=') && !argv[pos].starts_with('/') {
        pos += 1;
    }
    starts_with_isolated_chdir(&argv[pos..])
}

/// Whether a rendered start shell line (`Start::line()` or `Start::order_second()`) performs its own `cd`
/// inside an isolated OS-user boundary. Parses the leading `exec env ...` command so prompt prose in a
/// non-isolated command cannot spoof it.
pub(crate) fn has_isolated_inner_chdir(line: &str) -> bool {
    let head = if let Some(rest) = line.strip_prefix("order() { ") {
        rest.split_once(" \"$@\"; }").map_or(rest, |(body, _)| body)
    } else {
        line
    };
    let Ok(words) = split_words(head) else { return false };
    let mut i = 0;
    if words.get(i).map(String::as_str) == Some("exec") { i += 1; }
    if words.get(i).map(String::as_str) != Some("env") { return false; }
    i += 1;
    while i < words.len() {
        if words[i] == "-u" && i + 1 < words.len() {
            i += 2;
            continue;
        }
        if words[i].contains('=') && !words[i].starts_with('/') {
            i += 1;
            continue;
        }
        break;
    }
    has_isolated_inner_chdir_argv(&words[i..])
}

pub fn wrap_os_user_argv(
    launcher: &str,
    principal: &fleetd_infra::os_user::ResolvedPrincipal,
    env: &std::collections::BTreeMap<String, String>,
    unset: &[String],
    chdir: Option<&std::path::Path>,
    argv: &[String],
) -> Result<Vec<String>, SandboxUnavailable> {
    if launcher.trim().is_empty() {
        return Err(SandboxUnavailable(
            "trusted OS-user launcher path is empty; refusing without shared-login fallback".to_owned(),
        ));
    }
    if argv.is_empty() {
        return Err(SandboxUnavailable(
            "isolated start has no command argv; refusing without shared-login fallback".to_owned(),
        ));
    }
    if !fleetd_infra::os_user::valid_os_username(&principal.user) || principal.uid == 0 {
        return Err(SandboxUnavailable(format!(
            "invalid or privileged OS user {:?} (uid {}); refusing without shared-login fallback",
            principal.user, principal.uid
        )));
    }
    if !principal.home.is_absolute() {
        return Err(SandboxUnavailable(format!(
            "enrolled OS user '{}' has non-absolute home '{}'; refusing without shared-login fallback",
            principal.user,
            principal.home.display()
        )));
    }
    let fleetd_bin = crate::duty::fleetd_word();
    let mut out = vec![
        launcher.to_owned(),
        "-n".to_owned(),
        "-u".to_owned(),
        principal.user.clone(),
        "--".to_owned(),
        fleetd_bin,
        "seat-exec".to_owned(),
        "--uid".to_owned(),
        principal.uid.to_string(),
    ];
    if let Some(dir) = chdir.filter(|d| !d.as_os_str().is_empty()) {
        if !starts_with_isolated_chdir(argv) {
            out.push("--chdir".to_owned());
            out.push(dir.to_string_lossy().into_owned());
        }
    }
    out.push("--env".to_owned());
    out.push(format!(
        "PATH={}",
        env.get("PATH")
            .filter(|p| !p.is_empty())
            .map(String::as_str)
            .unwrap_or(ISOLATED_DEFAULT_PATH)
    ));
    if !env.contains_key("FAB_HOME") && !unset.iter().any(|u| u == "FAB_HOME") {
        out.push("--env".to_owned());
        out.push(format!("FAB_HOME={}", principal.home.join(".fab").to_string_lossy()));
    }
    for (k, v) in env {
        if !valid_env_name(k)
            || matches!(k.as_str(), "HOME" | "USER" | "LOGNAME" | "PATH")
            || unset.iter().any(|u| u == k)
        {
            continue;
        }
        out.push("--env".to_owned());
        out.push(format!("{k}={v}"));
    }
    out.push("--".to_owned());
    out.extend(argv.iter().cloned());
    Ok(out)
}

/// Wrap `argv` per `seats.sandbox_mode` AND (when `principal` is `Some`) bind the start to its enrolled
/// unprivileged OS user via [`wrap_os_user_argv`]. Fails closed on unsupported hosts without fallback.
#[allow(clippy::too_many_arguments)]
pub fn wrap_start_argv_with_os_user(
    fs: &dyn Fs,
    settings: &dyn Settings,
    argv: &[String],
    harness: Option<&str>,
    proxy_dir_hint: Option<String>,
    platform: &str,
    which: &dyn Fn(&str) -> Option<String>,
    req_common: &BwrapRequest,
    socket_for: &dyn Fn(&str) -> Option<String>,
    principal: Option<&fleetd_infra::os_user::ResolvedPrincipal>,
    unset: &[String],
) -> Result<Vec<String>, SandboxUnavailable> {
    let inner = wrap_start_argv(
        fs,
        settings,
        argv,
        harness,
        proxy_dir_hint,
        platform,
        which,
        req_common,
        socket_for,
    )?;
    let Some(principal) = principal else {
        return Ok(inner);
    };
    let launcher = match fleetd_infra::os_user::host_support(platform, which) {
        fleetd_infra::os_user::HostSupport::Supported { launcher } => launcher,
        fleetd_infra::os_user::HostSupport::Unsupported(why) => {
            return Err(SandboxUnavailable(format!(
                "{why}; refusing without shared-login fallback"
            )));
        }
    };
    let mut env = req_common.env.clone();
    if let Some(rel) = req_common.home.release_dir.as_deref() {
        let rel_bin = format!("{}/bin", rel.trim_end_matches('/'));
        if fs.is_dir(&rel_bin) {
            let base = env
                .get("PATH")
                .filter(|p| !p.is_empty())
                .map(String::as_str)
                .unwrap_or(ISOLATED_DEFAULT_PATH);
            if !base.split(':').any(|part| part == rel_bin) {
                env.insert("PATH".to_owned(), format!("{rel_bin}:{base}"));
            }
        }
    }
    let chdir = req_common
        .worktree
        .as_deref()
        .filter(|s| !s.is_empty())
        .map(std::path::Path::new);
    wrap_os_user_argv(&launcher, principal, &env, unset, chdir, &inner)
}

// -- the name/family↔model guard (`namedmodel.py`) --------------------------------------------------

pub const MODELS_BY_NAME_KEY: &str = "seat.models_by_name";
pub const MODEL_WINDOW_SUFFIX_KEY: &str = "seat.model_window_suffix";
pub const PROXY_EXTRA_MODELS_KEY: &str = "proxy.config_extra_models";
pub const SEAT_WINDOWS_KEY: &str = "compaction.seat_windows";
pub const WINDOW_CAP_TOKENS: i64 = 4_000_000;
pub const MIN_WINDOW_TOKENS: i64 = 100_000;

/// The one env name a per-seat window writes (`window.py` `WINDOW_ENV`); never `CLAUDE_CODE_MAX_CONTEXT_TOKENS`.
pub const WINDOW_ENV: &str = "CLAUDE_CODE_AUTO_COMPACT_WINDOW";
/// harnesses.py `WINDOW_NAMES`: the launch words that place a Claude seat's compaction (it compacts at the smaller).
pub const WINDOW_NAMES: [&str; 2] = [WINDOW_ENV, "CLAUDE_CODE_MAX_CONTEXT_TOKENS"];

/// The immutable inline `--settings` payload carrying ONLY [`WINDOW_ENV`] (`window.py` `inline_settings_json`:
/// `json.dumps({"env": {WINDOW_ENV: str(tokens)}}, separators=(",", ":"), sort_keys=True)`).
pub fn inline_settings_json(tokens: i64) -> String { serde_json::json!({"env": {WINDOW_ENV: tokens.to_string()}}).to_string() }

/// Every `--settings` value on a launch argv before its `--` (`window.py` `_settings_args`).
fn settings_args(argv: &[String]) -> Vec<&str> {
    let (mut found, mut i) = (Vec::new(), 0);
    while i < argv.len() {
        let tok = argv[i].as_str();
        if tok == "--" { break; }
        if tok == "--settings" && i + 1 < argv.len() { found.push(argv[i + 1].as_str()); i += 2; continue; }
        if let Some(v) = tok.strip_prefix("--settings=") { found.push(v); }
        i += 1;
    }
    found
}

/// True when any `--settings` value is not inline JSON, i.e. a mutable file path (`window.py` `has_file_settings_flag`).
pub fn has_file_settings_flag(argv: &[String]) -> bool { settings_args(argv).iter().any(|a| !a.trim().starts_with('{')) }

/// Lay a per-seat window override onto a claude start (`harnesses.py` `_apply_seat_window`, `window.py`): with no
/// override nothing changes; a mutable file-backed `--settings` REFUSES before `env` is touched; an explicit inline
/// `--settings` wins and nothing changes; otherwise `env` gets [`WINDOW_ENV`] and the argv an immutable inline
/// `--settings`, placed before `--`, else before a trailing first-turn prompt, else last.
pub fn apply_seat_window(
    seat: &str, window: Option<i64>, env: &mut std::collections::BTreeMap<String, String>, argv: Vec<String>, has_first_turn: bool,
) -> Result<Vec<String>, String> {
    let Some(win) = window else { return Ok(argv) };
    if has_file_settings_flag(&argv) {
        return Err(format!("seat {seat} has a saved compaction window ({win}) which cannot be combined with a mutable file-backed \
            --settings flag; use inline JSON --settings or reset the seat window to default"));
    }
    if argv.iter().take_while(|w| *w != "--").any(|w| w == "--settings" || w.starts_with("--settings=")) { return Ok(argv); }
    env.insert(WINDOW_ENV.into(), win.to_string());
    let mut out = argv;
    let at = match out.iter().position(|w| w == "--") { Some(at) => at, None if has_first_turn && out.len() >= 2 => out.len() - 1, None => out.len() };
    out.splice(at..at, ["--settings".to_owned(), inline_settings_json(win)]);
    Ok(out)
}

/// The launch-env overlay words (`harnesses.py` `ENV_KEY`): `<family>:<NAME>=<VALUE>` and `@<seat>:<NAME>=<VALUE>`.
pub const SEAT_ENV_KEY: &str = "seat.env";

/// Names a `seat.env` word may never set (`harnesses.py` `OWNED + STRIPPED + SCRUBBED + (ROLE_ENV, SECURE_STORE_ENV, MCP_TIMEOUT_ENV)`): this tree computes or strips each.
pub const SEAT_ENV_REFUSED: &[&str] = &[
    "CLAUDE_CONFIG_DIR", "FLEET_CHAT_NAME", "FLEET_SEAT_HARNESS", "FLEETD_KEY_FILE", KEY_PLACE_ENV, "FLEETD_SOCK", "FLEET_STATE_ROOT", "FLEET_HOME", "FAB_HOME", "PATH",
    "ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN", "FLEET_MODEL_BACKEND", "FLEET_CHAT_ROOM", "FLEET_RESTORE_LAUNCH",
    "FLEET_AGENT_HARNESS", "FLEET_NATIVE_SOCK",
    "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_BRIDGE_SESSION_ID", "ANTHROPIC_API_KEY",
    "FLEET_FOLLOW_ACCOUNT", "FLEET_WORK_INTEGRATOR", "FAB_WORK_INTEGRATOR", "MELD_WORK_INTEGRATOR",
    "FLEET_SEAT_ROLE", "CLAUDE_SECURESTORAGE_CONFIG_DIR", "MCP_TOOL_TIMEOUT",
    crate::harnesskeys::ACCOUNT_DIALOG_OFF,
];

/// Where the start found or looks for the seat's own key file, beside FLEETD_KEY_FILE, which a line of the shell profile may
/// set to the administrator's; empty when `seats.key_dir` is. The client reads it (go/client/internal/ownkey `Chosen`).
pub const KEY_PLACE_ENV: &str = "FLEET_SEAT_KEY_FILE";
pub const FAMILY_ENV: &str = "FLEET_MODEL_FAMILY";
pub const SECURE_STORE_ENV: &str = "CLAUDE_SECURESTORAGE_CONFIG_DIR";
pub const PCT_ENV: &str = "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE";
pub const FEEDBACK_PAIR: [(&str, &str); 2] = [("DISABLE_FEEDBACK_COMMAND", "1"), ("DISABLE_BUG_COMMAND", "1")];

pub fn adopted_env(record: &serde_json::Map<String, serde_json::Value>) -> std::collections::BTreeMap<String, String> {
    record.get("launch_env").and_then(serde_json::Value::as_object).into_iter().flatten()
        .filter(|(name, _)| valid_env_name(name) && (name.as_str() == "MCP_TOOL_TIMEOUT" || !SEAT_ENV_REFUSED.contains(&name.as_str())))
        .filter_map(|(name, value)| value.as_str().map(|v| (name.clone(), v.to_owned())))
        .collect()
}

/// One `seat.env` word as `(scope, NAME, VALUE)`, or None when it does not read (`harnesses.py` `ENV_WORD`:
/// `\A(@?[A-Za-z0-9._-]{1,64}):([A-Z_][A-Z0-9_]{0,127})=([^\x00-\x1f]{0,1024})\Z`).
fn env_word(word: &str) -> Option<(&str, &str, &str)> {
    let (scope, rest) = word.split_once(':')?;
    let (name, value) = rest.split_once('=')?;
    let bare = scope.strip_prefix('@').unwrap_or(scope);
    let scope_ok = (1..=64).contains(&bare.len()) && bare.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'));
    let mut nb = name.bytes();
    let name_ok = (1..=128).contains(&name.len()) && nb.next().is_some_and(|b| b.is_ascii_uppercase() || b == b'_')
        && nb.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_');
    let value_ok = value.chars().count() <= 1024 && !value.chars().any(|c| (c as u32) < 0x20);
    (scope_ok && name_ok && value_ok).then_some((scope, name, value))
}

/// `{NAME: VALUE}` a claude start of `family` carries from `seat.env` words, with `@<seat>` words laid over the family's;
/// a word for another scope, one that does not read, or one naming a refused name sets nothing (`harnesses.py`
/// `family_env`). A name two words of one scope give takes the later word.
pub fn family_env(words: &[String], family: Option<&str>, seat: Option<&str>) -> std::collections::BTreeMap<String, String> {
    let (family, seat) = (family.filter(|s| !s.is_empty()), seat.filter(|s| !s.is_empty()));
    let (mut out, mut own) = (std::collections::BTreeMap::new(), std::collections::BTreeMap::new());
    if family.is_none() && seat.is_none() { return out; }
    for word in words {
        let Some((scope, name, value)) = env_word(word) else { continue };
        if SEAT_ENV_REFUSED.contains(&name) { continue; }
        if family == Some(scope) { out.insert(name.to_owned(), value.to_owned()); }
        else if seat.is_some_and(|s| scope.strip_prefix('@') == Some(s)) { own.insert(name.to_owned(), value.to_owned()); }
    }
    out.extend(own);
    out
}

/// Does any `seat.env` word scoped to `family` or `@seat` name `target` (including keys in [`SEAT_ENV_REFUSED`])?
pub fn seat_env_names_key(words: &[String], family: Option<&str>, seat: Option<&str>, target: &str) -> bool {
    let (family, seat) = (family.filter(|s| !s.is_empty()), seat.filter(|s| !s.is_empty()));
    if family.is_none() && seat.is_none() { return false; }
    words.iter().any(|word| {
        let Some((scope, rest)) = word.split_once(':') else { return false };
        let Some((name, _)) = rest.split_once('=') else { return false };
        name == target && (family == Some(scope) || seat.is_some_and(|s| scope.strip_prefix('@') == Some(s)))
    })
}

pub fn extra_model_rows(words: &[String], named: &[String], taken: &[String]) -> Vec<(String, String)> {
    let (mut seen, mut rows) = (taken.iter().cloned().collect::<std::collections::BTreeSet<_>>(), Vec::new());
    for word in words {
        let Some((glob, ids)) = word.split_once('=') else { continue };
        let glob = glob.trim();
        if glob.is_empty() || !named.iter().any(|n| fnmatch_case(n, glob)) { continue; }
        for id in ids.split(',').map(str::trim) {
            if !id.is_empty() && seen.insert(id.to_owned()) { rows.push((id.to_owned(), id.to_owned())); }
        }
    }
    rows
}

/// Python `int(text)` for ASCII decimals (with optional sign and single internal `_`).
pub fn parse_py_int(text: &str) -> Option<i64> {
    let t = text.trim();
    let (neg, digits) = match t.as_bytes().first() { Some(b'-') => (true, &t[1..]), Some(b'+') => (false, &t[1..]), _ => (false, t) };
    if digits.is_empty() || digits.starts_with('_') || digits.ends_with('_') || digits.contains("__")
        || !digits.bytes().all(|b| b.is_ascii_digit() || b == b'_') { return None; }
    digits.chars().filter(|&c| c != '_').collect::<String>().parse::<i64>().ok().map(|n| if neg { -n } else { n })
}

pub fn seat_window_override(words: &[String], seat: &str, cap: i64) -> Option<i64> {
    words.iter().filter_map(|w| w.split_once('='))
        .filter(|(who, _)| *who == seat)
        .filter_map(|(_, v)| parse_py_int(v).filter(|n| (MIN_WINDOW_TOKENS..=cap).contains(n)))
        .next_back()
}

/// Replace `seat`'s words in `compaction.seat_windows` (`window.py` `set_window_word`). When its one word already stands, the
/// list keeps its order.
pub fn set_window_word(words: &[String], seat: &str, tokens: Option<i64>) -> Vec<String> {
    let (its, mut kept): (Vec<String>, Vec<String>) =
        words.iter().cloned().partition(|w| w.split_once('=').is_some_and(|(who, _)| who == seat));
    let word = tokens.map(|n| format!("{seat}={n}"));
    if its.iter().eq(&word) { return words.to_vec(); }
    kept.extend(word);
    kept
}

pub fn name_table(words: &[String]) -> Vec<(String, Vec<String>)> {
    let mut out = Vec::new();
    for word in words {
        let Some((glob, models)) = word.split_once('=') else {
            continue;
        };
        let names: Vec<String> = models
            .split(',')
            .map(str::trim)
            .filter(|m| !m.is_empty())
            .map(str::to_owned)
            .collect();
        let glob = glob.trim();
        if !glob.is_empty() && !names.is_empty() { out.push((glob.to_owned(), names)); }
    }
    out
}

fn bare(model: &str, suffix: &str) -> String {
    if !suffix.is_empty() && model.ends_with(suffix) {
        model[..model.len() - suffix.len()].to_owned()
    } else { model.to_owned() }
}

fn matching(table: &[(String, Vec<String>)], seat: &str, family: &str) -> Vec<(String, Vec<String>)> {
    table
        .iter()
        .filter(|(glob, _)| {
            (!seat.is_empty() && fnmatch_case(seat, glob))
                || (!family.is_empty() && fnmatch_case(family, glob))
        })
        .cloned()
        .collect()
}

/// The name table and window suffix [`name_inputs`] resolves.
type NameInputs = (Vec<(String, Vec<String>)>, String);

/// Where the name words and suffix come from, resolved once for the guard functions.
fn name_inputs(settings: &dyn Settings) -> Result<NameInputs, Error> {
    let words = word_list(settings, MODELS_BY_NAME_KEY)?;
    let suffix = match settings.setting(MODEL_WINDOW_SUFFIX_KEY) {
        Lookup::Value(v) => v.as_str().map(str::to_owned).unwrap_or_default(),
        Lookup::Absent => String::new(),
        Lookup::Unreadable(why) => return Err(Error::unreadable(why)),
    };
    Ok((name_table(&words), suffix))
}

pub fn refusal(
    settings: &dyn Settings,
    record: &serde_json::Map<String, serde_json::Value>,
    model: &str,
) -> Result<Option<String>, Error> {
    if model.is_empty() { return Ok(None); }
    let (table, suffix) = name_inputs(settings)?;
    let seat = record.get("seat").and_then(|v| v.as_str()).unwrap_or("");
    let family = record.get("family").and_then(|v| v.as_str()).unwrap_or("");
    let asked = bare(model, &suffix);
    for (glob, models) in matching(&table, seat, family) {
        let hit_seat = !seat.is_empty() && fnmatch_case(seat, &glob);
        let who = if hit_seat { seat } else { family };
        let allowed: std::collections::BTreeSet<String> =
            models.iter().map(|m| bare(m, &suffix)).collect();
        if !allowed.contains(&asked) {
            let kind = if hit_seat { "seat" } else { "family" };
            let models_join = models.join(" or ");
            let word = format!("{glob}={}", models.join(","));
            return Ok(Some(format!(
                "{kind} {who} is named for {models_join} ({MODELS_BY_NAME_KEY} word '{word}'), and {model} is outside \
                 it. Run that model on a seat named for it, or change the word with `fleet settings set \
                 {MODELS_BY_NAME_KEY}`"
            )));
        }
    }
    Ok(None)
}

pub fn named(
    settings: &dyn Settings,
    record: &serde_json::Map<String, serde_json::Value>,
) -> Result<Vec<String>, Error> {
    let (table, suffix) = name_inputs(settings)?;
    let seat = record.get("seat").and_then(|v| v.as_str()).unwrap_or("");
    let family = record.get("family").and_then(|v| v.as_str()).unwrap_or("");
    let mut found: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for (_glob, models) in matching(&table, seat, family) {
        for m in models { found.insert(bare(&m, &suffix)); }
    }
    Ok(found.into_iter().collect())
}

pub fn launch_models(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for (at, word) in argv.iter().enumerate() {
        if word == "--" { break; }
        if word == "--model" && at + 1 < argv.len() {
            out.push(argv[at + 1].clone());
        } else if let Some(rest) = word.strip_prefix("--model=") { out.push(rest.to_owned()); }
    }
    out
}


pub fn word_list(settings: &dyn Settings, key: &str) -> Result<Vec<String>, Error> { words_from(settings, key, true) }

pub fn words_from(settings: &dyn Settings, key: &str, drop_none: bool) -> Result<Vec<String>, Error> {
    match settings.setting(key) {
        Lookup::Absent => Ok(Vec::new()),
        Lookup::Unreadable(why) => Err(Error::unreadable(why)),
        Lookup::Value(serde_json::Value::Array(items)) => Ok(items
            .iter()
            .filter_map(|v| v.as_str())
            .filter(|word| !word.is_empty() && !(drop_none && *word == "none"))
            .map(str::to_owned)
            .collect()),
        Lookup::Value(serde_json::Value::String(one)) => {
            if one.is_empty() || (drop_none && one == "none") {
                Ok(Vec::new())
            } else { Ok(vec![one]) }
        }
        Lookup::Value(serde_json::Value::Null) => Ok(Vec::new()),
        Lookup::Value(other) => Err(Error::unreadable(format!(
            "{key} is neither a word list nor a word: {other}"
        ))),
    }
}

pub fn keyed(settings: &dyn Settings, key: &str, word: &str) -> Result<Option<String>, Error> {
    let mut found = None;
    for entry in word_list(settings, key)? {
        if let Some((name, value)) = entry.split_once('=') {
            if name.trim() == word && !value.trim().is_empty() { found = Some(value.trim().to_owned()); }
        }
    }
    Ok(found)
}

pub fn wall_regex(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn Settings) -> Result<Option<String>, Error> {
    let fam = program_row(record);
    let mut parts: Vec<String> = record.get("limit_regex").and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).into_iter().collect();
    let cli = record.get("cli").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).or_else(|| fam.and_then(|f| f.cli));
    let cat = match cli {
        Some(c) => keyed(settings, "seats.vendor_cli_limit_regex", c)?,
        None => match record.get("harness").and_then(|v| v.as_str()).filter(|s| !s.is_empty()) {
            Some(h) => keyed(settings, "seats.wall_regex_by_harness", h)?,
            None => None,
        },
    };
    if let Some(word) = cat.filter(|w| !parts.contains(w)) { parts.push(word); }
    Ok((!parts.is_empty()).then(|| parts.join("|")))
}

pub fn wall_zone(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn Settings) -> Result<Option<String>, Error> {
    if program_row(record).filter(|f| f.harness == VENDOR_CLI).and_then(|f| f.cli).is_none() { return Ok(None); }
    Ok(zone_of(record, &word_list(settings, ZONE_KEY)?))
}

/// `seats.vendor_reset_zone`: the `<provider>=<IANA zone>` words a vendor CLI's bare reset clock is read in.
pub const ZONE_KEY: &str = "seats.vendor_reset_zone";

/// [`wall_zone`] over words a caller already read (the gather's own settings reader): the one zone every wall reader of
/// a seat reads its reset in.
pub fn zone_of(record: &serde_json::Map<String, serde_json::Value>, zones: &[String]) -> Option<String> {
    let cli = program_row(record).filter(|f| f.harness == VENDOR_CLI).and_then(|f| f.cli)?;
    crate::health::vendor_zone(cli, zones)
}

/// Shipped dismiss keys for modal vendor CLIs (`<cli>=<key>`).
const VENDOR_CLI_DISMISS_KEYS: &[&str] = &["opencode=esc"];

pub fn dismiss_key(record: &serde_json::Map<String, serde_json::Value>, _settings: &dyn Settings) -> Result<Option<String>, Error> {
    let Some(fam) = program_row(record).filter(|f| f.wall_dialog.is_some()) else { return Ok(None); };
    let Some(cli) = record.get("cli").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).or(fam.cli) else { return Ok(None); };
    Ok(VENDOR_CLI_DISMISS_KEYS.iter().find_map(|w| {
        let (k, v) = w.split_once('=')?;
        k.trim().eq_ignore_ascii_case(cli).then(|| v.trim().to_owned()).filter(|s| !s.is_empty())
    }))
}

/// The pane line regex a seat's CLI prints when a turn finishes (`Family::turn_end`), or None.
pub fn turn_end(record: &serde_json::Map<String, serde_json::Value>) -> Option<&'static str> {
    program_row(record).and_then(|f| f.turn_end)
}


/// Where a catalog vendor CLI is installed (`seats.vendor_cli_bin`): one `<cli>=<path>` word, filled as `{bin}` into its
/// launch line and login check, a leading `~/` read as the Home's user's. OpenCode v2 ships at
/// `~/.local/opt/opencode-<ver>/opencode`, so a fresh install runs the binary where it was put, never a hand-made link.
pub const VENDOR_BIN_KEY: &str = "seats.vendor_cli_bin";

/// Shipped allowance read commands per catalog vendor CLI (`usage_cmd`), with [`SLOTS`] filled.
pub const VENDOR_CLI_USAGE_CMDS: &[(&str, &str)] = &[(
    "grok",
    r#"timeout 60 grok usage --json 2>/dev/null | python3 -I -c 'import datetime as d,json,sys;u=json.load(sys.stdin);r=d.datetime.fromisoformat(u["resetsAt"].replace("Z","+00:00"));m=max(0,int((r-d.datetime.now(d.timezone.utc)).total_seconds()//60));print("%d%% used, resets in %dh %dm"%(u["usedPercent"],m//60,m%60))'"#,
)];

pub const VENDOR_CLI_KEYS: &[(&str, &str, bool)] = &[
    ("agent_cmd", "seats.vendor_cli_cmd", true),
    ("require_cmd", "seats.vendor_cli_login_check", true),
    ("login_hint", "seats.vendor_cli_login_hint", false),
    ("limit_regex", "seats.vendor_cli_limit_regex", false),
];

pub const SLOTS: &[&str] = &["model", "repo", "worktree", "room", "seatdir", "globaldir", "bin"];

/// The Home folders a catalog line's slots are rendered from: the seats root (`{seatdir}` is the seat's folder under
/// it), the fleet's `_global` (`{globaldir}`), and the user home a `~/` install path is read against.
pub struct CatalogHome<'a> {
    pub seats_root: &'a std::path::Path,
    pub global_dir: &'a std::path::Path,
    pub user_home: &'a std::path::Path,
}

pub fn fill_slots(template: &str, values: &std::collections::BTreeMap<&str, Option<String>>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        match after.find('}').map(|close| &after[..close]).filter(|slot| SLOTS.contains(slot)) {
            Some(slot) => {
                out.push_str(&rest[..open]);
                out.push_str(&quote(values.get(slot).and_then(|v| v.as_deref()).unwrap_or("")));
                rest = &after[slot.len() + 1..];
            }
            // Not a slot: the brace and what precedes it stay as written.
            None => {
                out.push_str(&rest[..=open]);
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

pub fn catalog(
    record: &serde_json::Map<String, serde_json::Value>,
    settings: &dyn Settings,
    home: &CatalogHome<'_>,
    model: Option<&str>,
) -> Result<serde_json::Map<String, serde_json::Value>, Error> {
    use serde_json::Value;
    let text = |field: &str| record.get(field).and_then(Value::as_str).filter(|s| !s.is_empty()).map(str::to_owned);
    let Some(cli) = text("cli") else { return Ok(record.clone()) };
    let seat = text("seat").unwrap_or_default();
    if cli.len() > 64 || !cli.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-')) {
        return Err(Error::refused(format!("{seat} names CLI {cli:?}, which is no catalog word")));
    }
    if text("agent_cmd").is_none() && keyed(settings, "seats.vendor_cli_cmd", &cli)?.is_none() {
        return Err(Error::refused(format!(
            "{seat} names CLI {cli:?}, and seats.vendor_cli_cmd has no `{cli}=<command>` word: add one, or record the seat's own --agent-cmd"
        )));
    }
    let chosen = match model.filter(|m| !m.is_empty()).map(str::to_owned).or_else(|| text("model")) {
        Some(m) => m,
        None => keyed(settings, "seats.vendor_cli_model", &cli)?.ok_or_else(|| {
            Error::refused(format!("{seat} names CLI {cli:?}, and neither its spawn, its record nor seats.vendor_cli_model names a model"))
        })?,
    };
    if let Some(shape) = keyed(settings, "seats.vendor_cli_model_regex", &cli)? {
        let rx = fleetd_infra::regex::python(&format!("^(?:{shape})\\z"))
            .map_err(|e| Error::refused(format!("{seat}: seats.vendor_cli_model_regex's {cli:?} word is no regex ({e})")))?;
        if !rx.is_match(&chosen) {
            return Err(Error::refused(format!(
                "{seat}: model {chosen:?} is outside CLI {cli:?}'s models (seats.vendor_cli_model_regex {shape}); nothing was started"
            )));
        }
    }
    let installed = keyed(settings, VENDOR_BIN_KEY, &cli)?
        .map(|word| fleetd_infra::fs::configwrite::expand_path(&word, Some(home.user_home)).display().to_string());
    let values: std::collections::BTreeMap<&str, Option<String>> = [
        ("model", Some(chosen.clone())),
        ("repo", text("repo")),
        ("worktree", text("worktree")),
        ("room", text("room")),
        ("seatdir", Some({
            let own = crate::record::seat_dir(home.seats_root, &seat)?;
            // A renamed OpenCode seat starts where its conversation lies.
            if cli == "opencode" { crate::opencodestore::seat_folder(home.global_dir, home.seats_root, &seat) } else { own }.display().to_string()
        })),
        ("globaldir", Some(home.global_dir.display().to_string())),
        ("bin", installed),
    ]
    .into_iter()
    .collect();
    let mut out = record.clone();
    out.insert("model".into(), Value::String(chosen));
    for (field, key, shell) in VENDOR_CLI_KEYS {
        if text(field).is_some() {
            continue;
        }
        if let Some(value) = keyed(settings, key, &cli)? {
            out.insert((*field).into(), Value::String(if *shell { fill_slots(&value, &values) } else { value }));
        }
    }
    if text("usage_cmd").is_none() {
        if let Some((_, cmd)) = VENDOR_CLI_USAGE_CMDS.iter().find(|(k, _)| *k == cli) {
            out.insert("usage_cmd".into(), Value::String(fill_slots(cmd, &values)));
        }
    }
    Ok(out)
}

/// Every start reaches this one boundary, so a record that already carries an outside model refuses to
/// start instead of starting on it. The refusal and its cure sentence are [`refusal`]'s.
pub fn named_model_guard(
    settings: &dyn Settings,
    record: &serde_json::Map<String, serde_json::Value>,
    words: &[String],
    models: &[String],
) -> Result<(), Error> {
    let mut all: Vec<String> = models.to_vec();
    all.extend(launch_models(words));
    let seat = record.get("seat").and_then(|v| v.as_str()).unwrap_or("");
    for chosen in all {
        if let Some(why) = refusal(settings, record, &chosen)? {
            return Err(Error::refused(format!(
                "{why}; nothing was started. `fleet seat model {seat} <model>` records one inside it"
            )));
        }
    }
    Ok(())
}

// -- the paid-family gate (`paidgate.py`) -----------------------------------------------------------

pub const METERED_KEY: &str = "seat.metered_families";
pub const ALLOWED_KEY: &str = "seat.paid_families_allowed";
pub const NATIVE_HARNESS: &str = "claude-native";

pub fn named_family(
    record: &serde_json::Map<String, serde_json::Value>,
    native: Option<&str>,
) -> Option<String> {
    if let Some(family) = record.get("family").and_then(|v| v.as_str()) {
        if !family.is_empty() { return Some(family.to_owned()); }
    }
    if record.get("harness").and_then(|v| v.as_str()) == Some(NATIVE_HARNESS) { return native.map(str::to_owned); }
    None
}

pub fn paid_family_of(
    settings: &dyn Settings,
    record: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<String>, Error> {
    let native = match settings.setting("seats.native_family") {
        Lookup::Value(v) => v.as_str().map(str::to_owned),
        Lookup::Absent => None,
        Lookup::Unreadable(why) => return Err(Error::unreadable(why)),
    };
    Ok(named_family(record, native.as_deref()))
}

pub(crate) fn is_family_word(word: &str) -> bool {
    let bytes = word.as_bytes();
    let len_ok = (1..=32).contains(&bytes.len());
    len_ok
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

pub fn paid_refusal(
    settings: &dyn Settings,
    record: &serde_json::Map<String, serde_json::Value>,
    verb: &str,
) -> Result<Option<String>, Error> {
    let Some(family) = paid_family_of(settings, record)? else {
        return Ok(None);
    };
    if !is_family_word(&family) { return Ok(None); }
    let metered = words_from(settings, METERED_KEY, false)?;
    if !metered.iter().any(|f| f == &family) { return Ok(None); }
    let allowed = words_from(settings, ALLOWED_KEY, false)?;
    if allowed.iter().any(|f| f == &family) { return Ok(None); }
    Ok(Some(format!(
        "{verb}: family '{family}' is METERED ({METERED_KEY} names it: every token its seats spend is the owner's money) \
         and is not on his allow-list {ALLOWED_KEY}. Admitting it is HIS call: he adds it to that owner-only setting \
         himself, and an agent cannot write either key (the write needs identity.add, the admin key fleetd mints). A \
         family that spends nothing starts as it did: pick a free family, or one he has already allowed."
    )))
}

// -- a driven vendor seat's record rewrites (`driver.py`) ------------------------------------------

pub const NEVER: &[&str] = &["none", "never", "-"];
pub const AGY_LAUNCH: &str = "antigravity_launch";

/// A state dir holding an exit.json and an empty queue names a driver that is gone. A queue absent or
/// unreadable keeps the driver: only a READ empty queue retires it, never an unread instrument.
pub fn live_state(
    record: &serde_json::Map<String, serde_json::Value>,
    fs: &dyn Fs,
) -> Option<String> {
    let directory = record.get("driver_state").and_then(|v| v.as_str())?;
    if directory.is_empty() { return None; }
    if !fs.exists(&format!("{directory}/exit.json")) { return Some(directory.to_owned()); }
    match fs.list_dir(&format!("{directory}/queue")) {
        Some(names) => {
            let queued = names.iter().any(|name| !name.starts_with('.'));
            if queued {
                Some(directory.to_owned())
            } else { None }
        }
        None => Some(directory.to_owned()),
    }
}

pub fn model_shape(model: &str) -> bool {
    let Some(body) = model.strip_suffix("[1m]").or(Some(model)) else {
        return false;
    };
    let bytes = body.as_bytes();
    if bytes.is_empty() || bytes.len() > 100 { return false; }
    if !bytes[0].is_ascii_alphanumeric() { return false; }
    bytes[1..].iter().all(|b| {
        b.is_ascii_alphanumeric() || matches!(*b, b'.' | b'_' | b':' | b'/' | b'@' | b'+' | b'-')
    })
}

pub fn launch_model(args: &[String]) -> Option<String> {
    let mut args = args;
    if args.len() >= 3 && args[0] == "cd" && args[2] == "&&" { args = &args[3..]; }
    loop {
        match args.first().map(String::as_str) {
            Some("exec") => args = &args[1..],
            Some("env") => {
                args = &args[1..];
                while let Some(tok) = args.first().map(String::as_str) {
                    if tok == "--" {
                        args = &args[1..];
                        break;
                    }
                    if matches!(tok, "-u" | "-C" | "-S") && args.len() >= 2 {
                        args = &args[2..];
                    } else if (tok.starts_with('-')
                        && tok != "--model"
                        && !tok.starts_with("--model="))
                        || is_env_assign(tok)
                    {
                        args = &args[1..];
                    } else {
                        break;
                    }
                }
            }
            Some(w) if is_env_assign(w) => args = &args[1..],
            _ => break,
        }
    }
    if let Some(first) = args.first() {
        if first.rsplit('/').next() == Some("bwrap") {
            if let Some(at) = args.iter().position(|w| w == "--") { args = &args[at + 1..]; }
        }
    }
    let mut models: Vec<Option<String>> = Vec::new();
    for (at, word) in args.iter().enumerate() {
        if word == "--" { break; }
        if word == "--model" {
            models.push(args.get(at + 1).cloned());
        } else if let Some(rest) = word.strip_prefix("--model=") { models.push(Some(rest.to_owned())); }
    }
    match models.as_slice() {
        [Some(one)] if model_shape(one) => Some(one.clone()),
        _ => None,
    }
}

/// A value neither reads as is UNKNOWN, never a guess: the coordinator parses this field with
/// `datetime.fromisoformat` at startup, so a value this tree cannot read is one that kills the seat at
/// once.
pub fn until_epoch(value: &serde_json::Value) -> (Option<f64>, Option<String>) {
    match value {
        serde_json::Value::Bool(_) => (None, Some("its record's `until` is a boolean, not an instant".to_owned())),
        serde_json::Value::Number(n) => match n.as_f64() {
            Some(epoch) => (Some(epoch), None),
            None => (None, Some("its record's `until` is not an instant".to_owned())),
        },
        serde_json::Value::String(text) => {
            // `text = value.strip()`, then float(text), then strict_ts_epoch(text); value in the error.
            let stripped = text.trim();
            if stripped.is_empty() { return (None, Some("its record's `until` is empty".to_owned())); }
            if let Ok(epoch) = stripped.parse::<f64>() { return (Some(epoch), None); }
            // `pk.strict_ts_epoch` reads exactly `%Y-%m-%dT%H:%M:%SZ`; the rest is refused.
            match fleetd_infra::time::strict_ts_epoch(stripped) {
                Some(epoch) => (Some(epoch), None),
                None => (
                    None,
                    Some(format!(
                        "its record's `until` {} is not an instant (YYYY-MM-DDTHH:MM:SSZ or epoch seconds), and \
                         the coordinator parses it at startup",
                        py_repr(text)
                    )),
                ),
            }
        }
        _ => (None, Some("its record's `until` is empty".to_owned())),
    }
}

/// The spans are what makes a rewrite safe: the one word that moves is spliced in place, so every other
/// byte of the command (a redirect, a pipe, a quoted prompt) is the byte it was. `end` is the word's own
/// last byte: a trailing escaped space belongs to the word, so the trim stops at a backslash.
pub fn tokens(command: &str) -> Result<Vec<(String, usize, usize)>, String> {
    let bytes = command.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    let len = bytes.len();
    while i < len {
        // Skip leading whitespace (a word starts at the first non-space byte).
        while i < len && matches!(bytes[i], b' ' | b'\t' | b'\n' | b'\r') { i += 1; }
        if i >= len { break; }
        let start = i;
        let mut word = String::new();
        let mut in_token = false;
        while i < len {
            let c = bytes[i];
            if matches!(c, b' ' | b'\t' | b'\n' | b'\r') { break; }
            match c {
                b'\\' => {
                    if i + 1 >= len { return Err("No escaped character".to_owned()); }
                    if bytes[i + 1] == b'\n' {
                        i += 2;
                        continue;
                    }
                    word.push(bytes[i + 1] as char);
                    in_token = true;
                    i += 2;
                }
                b'\'' => {
                    let mut j = i + 1;
                    while j < len && bytes[j] != b'\'' {
                        word.push(bytes[j] as char);
                        j += 1;
                    }
                    if j >= len { return Err("No closing quotation".to_owned()); }
                    in_token = true;
                    i = j + 1;
                }
                b'"' => {
                    let mut j = i + 1;
                    let mut closed = false;
                    while j < len {
                        if bytes[j] == b'"' {
                            closed = true;
                            break;
                        }
                        if bytes[j] == b'\\' && j + 1 < len {
                            let next = bytes[j + 1];
                            if next == b'\n' {
                                j += 2;
                                continue;
                            }
                            if matches!(next, b'"' | b'\\' | b'$' | b'`') {
                                word.push(next as char);
                                j += 2;
                                continue;
                            }
                        }
                        word.push(bytes[j] as char);
                        j += 1;
                    }
                    if !closed { return Err("No closing quotation".to_owned()); }
                    in_token = true;
                    i = j + 1;
                }
                _ => {
                    word.push(c as char);
                    in_token = true;
                    i += 1;
                }
            }
        }
        let mut end = i;
        // Trim the whitespace that ended the word, but a trailing escaped space stays with the word.
        while end > start
            && matches!(bytes[end - 1], b' ' | b'\t' | b'\n')
            && !is_escaped(command, end - 1)
        {
            end -= 1;
        }
        if in_token { out.push((word, start, end)); }
    }
    Ok(out)
}

fn splice(command: &str, start: usize, end: usize, value: &str) -> String {
    format!("{}{}{}", &command[..start], quote(value), &command[end..])
}

const MODEL_FILE_CLIS: &[&str] = &["opencode"];

pub fn with_model(
    record: &serde_json::Map<String, serde_json::Value>,
    model: &str,
) -> (Option<serde_json::Map<String, serde_json::Value>>, Option<String>) {
    if record.get("cli").and_then(|v| v.as_str()).is_some_and(|cli| MODEL_FILE_CLIS.contains(&cli)) {
        let mut fields = serde_json::Map::from_iter([("model".into(), serde_json::Value::String(model.to_owned()))]);
        if let (Some(req), Some(old)) = (record.get("require_cmd").and_then(|v| v.as_str()), record.get("model").and_then(|v| v.as_str())) {
            if !old.is_empty() && old != model && req.contains(old) {
                fields.insert("require_cmd".into(), serde_json::Value::String(req.replace(old, model)));
            }
        }
        return (Some(fields), None);
    }
    let command = match record.get("agent_cmd").and_then(|v| v.as_str()) {
        Some(cmd) if !cmd.trim().is_empty() => cmd,
        _ => return (None, Some(format!("its record carries no agent_cmd to aim at {model}"))),
    };
    let toks = match tokens(command) {
        Ok(toks) => toks,
        Err(why) => return (None, Some(why)),
    };
    let at: Vec<usize> = toks
        .iter()
        .enumerate()
        .filter(|(_, (w, _, _))| w == "--model" || w.starts_with("--model="))
        .map(|(i, _)| i)
        .collect();
    let refuse = || {
        (
            None,
            Some(format!(
                "its agent_cmd names no single `--model <value>` token, so this tree cannot aim it at {model}"
            )),
        )
    };
    if at.len() != 1 { return refuse(); }
    let idx = at[0];
    let (old, agent_cmd) = if let Some(rest) = toks[idx].0.strip_prefix("--model=") {
        let (start, end) = (toks[idx].1, toks[idx].2);
        (rest.to_owned(), format!("{}--model={}{}", &command[..start], quote(model), &command[end..]))
    } else {
        if idx + 1 >= toks.len() { return refuse(); }
        let (old, start, end) = toks[idx + 1].clone();
        (old, splice(command, start, end, model))
    };
    let mut fields = serde_json::Map::new();
    fields.insert("model".into(), serde_json::Value::String(model.to_owned()));
    fields.insert("agent_cmd".into(), serde_json::Value::String(agent_cmd));
    if let Some(require) = record.get("require_cmd").and_then(|v| v.as_str()) {
        if !old.is_empty() && old != model && require.contains(&old) {
            fields.insert(
                "require_cmd".into(),
                serde_json::Value::String(require.replace(&old, model)),
            );
        }
    }
    (Some(fields), None)
}

/// The record fields that make a vendor seat's launch line run `model`, the ONE aimer every writer and every start
/// shares (`fleet seat set --model`, `fleet seat model`, and the start a relaunch, resume or wake builds).
pub fn same_model(a: &str, b: &str) -> bool {
    let under = |bare: &str, full: &str| !bare.contains('/') && full.rsplit_once('/').is_some_and(|(_, tail)| tail == bare);
    a == b || under(a, b) || under(b, a)
}

pub fn aim_at_model(
    record: &serde_json::Map<String, serde_json::Value>,
    model: &str,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let only_model = || serde_json::Map::from_iter([("model".into(), serde_json::Value::String(model.to_owned()))]);
    let command = record.get("agent_cmd").and_then(|v| v.as_str()).filter(|c| !c.trim().is_empty());
    let model_file = record.get("cli").and_then(|v| v.as_str()).is_some_and(|cli| MODEL_FILE_CLIS.contains(&cli));
    if command.is_none() && !model_file { return Ok(only_model()); }
    // THE LINE KEEPS ITS OWN SPELLING: a line already running the record's model ([`same_model`]) is left as written, and a
    // line that spells no prefix is aimed at the record's last segment.
    let bare = model.rsplit('/').next().unwrap_or(model);
    let spelled = match command.and_then(|c| launch_model(&split_words(c).ok()?)) {
        Some(old) if same_model(&old, model) => return Ok(only_model()),
        Some(old) if !old.contains('/') => bare,
        _ => model,
    };
    match with_model(record, spelled) {
        (Some(mut fields), _) => {
            fields.insert("model".into(), serde_json::Value::String(model.to_owned()));
            Ok(fields)
        }
        (None, why) => {
            let names_a_model = command.is_some_and(|c| match tokens(c) {
                Ok(toks) => toks.iter().any(|(w, _, _)| w == "--model" || w.starts_with("--model=")),
                Err(_) => true,
            });
            if names_a_model { Err(why.unwrap_or_else(|| format!("its agent_cmd cannot be aimed at {model}"))) } else { Ok(only_model()) }
        }
    }
}

/// The coordinator's `--repo` is the clone it confirms a claimed sha in, and the recorded `agent_cmd`
/// opens with `cd <path> && exec ...`; both name the same folder, so both move together. A command with
/// no leading `cd` keeps its words: only the folder the record names moves.
pub fn with_cwd(
    record: &serde_json::Map<String, serde_json::Value>,
    cwd: &str,
) -> (Option<serde_json::Map<String, serde_json::Value>>, Option<String>) {
    let command = match record.get("agent_cmd").and_then(|v| v.as_str()) {
        Some(cmd) if !cmd.trim().is_empty() => cmd,
        _ => return (None, Some(format!("its record carries no agent_cmd to run in {cwd}"))),
    };
    let toks = match tokens(command) {
        Ok(toks) => toks,
        Err(why) => return (None, Some(why)),
    };
    let mut fields = serde_json::Map::new();
    fields.insert("repo".into(), serde_json::Value::String(cwd.to_owned()));
    if toks.len() >= 3 && toks[0].0 == "cd" && toks[2].0 == "&&" {
        let (_word, start, end) = toks[1].clone();
        fields.insert(
            "agent_cmd".into(),
            serde_json::Value::String(splice(command, start, end, cwd)),
        );
    }
    (Some(fields), None)
}
