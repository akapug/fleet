//! `recipe` — B4 harness launch recipes per family (MAP.md section 4).
//!
//! Ported from gen3 `fleetd/seats/` (MAP.md section 6): `harnesses.py` (the family adapter table and the
//! launch line), `sandbox.py` (bwrap), `namedmodel.py` (the name/family↔model guard), `paidgate.py`
//! (the owner's metered-family gate) and `driver.py` (a driven vendor seat's record rewrites). Every
//! branch below names the gen3 `file:line` it came from.
//!
//! THE RULING (row `95f63390fd65`). A gen5 reader NEVER COLLAPSES. An unreadable setting is
//! [`Lookup::Unreadable`]; an absent one is [`Lookup::Absent`]; they never compare equal. gen3's
//! `home.setting(key)` both raised `KeyError` (absent) and could fail to read at all; gen3's readers
//! folded the ABSENCE into a benign default — `_words` returns `()` for a `KeyError` (`harnesses.py:213-218`),
//! `sandbox_mode` returns `"off"` (`sandbox.py:46-57`) — and mostly let the unreadable read abort the
//! start. The gen5 split keeps the two apart: every
//! setting is read through [`Settings`] and the reading is never widened. Where gen3 took a confident
//! action on an absent value, that ACTION survives as a small named policy function at the
//! CONSUMER, citing the line — [`word_list`], [`bool_flag`]; where gen3 aborted on an unreadable one,
//! the consumer refuses ([`sandbox_mode`], [`oom_value_opt`]). Parity of what is blocked or allowed
//! lives there, not in the reader. So an unreadable recipe is not an empty recipe.
//!
//! WHAT THIS SLICE OWNS, AND THE SEAM. This module carries the parts of a recipe that stand on their
//! own: the family adapter table and [`family_of`] / [`hookless`] (which `facts` reads), the rendered
//! [`Start::line`], the bwrap sandbox, the named-model guard, the paid-family gate and the driver
//! rewrites — each pure or reaching only the standard library, so each is proven here against values
//! captured from RUNNING gen3 (never from its assertions). The launch ORCHESTRATION (`_start_for`,
//! `harnesses.py:1719`) is not faked here: it reads a seat home (`launch_home`, `setting`,
//! `socket_for`, `isolation_env`), a pane host (`hosts.coordinator`), an identity (`title`,
//! `pane_folder`), the token source, the workspace environment and the proxy config — modules that are
//! still `slice 2` stubs in this crate. Its branch map (native / proxy / vendor-direct / vendor-
//! coordinator / launcher, each with the gen3 line that decides it) is recorded on [`Start`] so the
//! lane that lands `home`, `host` and `identity` builds it on this table instead of beside it.

use crate::pytext::epoch_ts;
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
    /// The key read to a value (a string, a bool, an int, a list — gen3's `setting` returns any of them).
    Value(serde_json::Value),
    /// The home could not be read at all: a catalog that would not decode, a store that would not open.
    /// UNKNOWN — never `Absent`, never a value.
    Unreadable(String),
}

impl Lookup {
    /// Is this a known absence (the benign default)?
    pub fn is_absent(&self) -> bool { matches!(self, Lookup::Absent) }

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

/// The home a recipe reads its settings from. gen3's `home.setting(key)` (`harnesses.py`, `home.py`)
/// returns a Python value or raises; the port fixes that into three states so a caller cannot lose the
/// difference between "not set" and "would not read".
pub trait Settings {
    /// Read `key`. Absent is [`Lookup::Absent`], an unreadable catalog is [`Lookup::Unreadable`].
    fn setting(&self, key: &str) -> Lookup;
}

/// How a turn is measured: the hook record, or the coordinator's row plus the pane's last output.
pub const TURN_HOOKS: &str = "hooks";
/// The driver turn source (`harnesses.py:5`).
pub const TURN_DRIVER: &str = "driver";

/// The three harness transports (`harnesses.py:21-23`).
pub const CLAUDE_NATIVE: &str = "claude-native";
/// Claude Code in front of another family's card (`harnesses.py:22`).
pub const CLAUDE_PROXY: &str = "claude-proxy";
/// A vendor's own CLI in the pane (`harnesses.py:23`).
pub const VENDOR_CLI: &str = "vendor-cli";

/// The harness word a driven seat's turn source is `vendor-cli` for (`harnesses.py:165-166`).
pub fn turn_source(harness: &str) -> &'static str {
    if harness == VENDOR_CLI {
        TURN_DRIVER
    } else { TURN_HOOKS }
}

/// One limit a family's spend counts against (`harnesses.py:262-272`). `kind` is one of
/// [`METER_KINDS`], `counts` one of [`COUNTS`]; `source` is the reader (a path, or None:
/// unmeasured); `limit` the ceiling in the unit `counts` names (None: the vendor publishes no number).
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

/// A family's fold target and its range in tokens (`harnesses.py:275-280`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fold {
    /// The token count a fold aims at.
    pub target: i64,
    /// The low end of the acceptable band.
    pub low: i64,
    /// The high end of the acceptable band.
    pub high: i64,
}

/// The per-family answers `fleet seat fold` needs (`harnesses.py:283-312`). A field left `None` is
/// UNMEASURED: the family is capability-gated and fold refuses it by name rather than guessing a
/// Claude shape.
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
    /// The prefix cv's catalog puts before the family's native session id.
    pub cv_id_prefix: Option<&'static str>,
    /// `cv port --thinking` for the read-out.
    pub cv_thinking: Option<&'static str>,
    /// fleet's own writer for the family's store; None: cv ports the fold back.
    pub writer: Option<&'static str>,
    /// File path template in the family's own store (`~` = launch HOME, `{session}` = id, one `*` = any folder; gen3 14e124b2).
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

/// Where a vendor family's MCP servers are declared (`harnesses.py:314-322`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct McpSource {
    /// Config files each holding one `mcpServers` map (`~`, `{worktree}`, `*` a glob).
    pub files: &'static [&'static str],
    /// The CLI's own listing verb, for a CLI that imports servers from other tools' configs.
    pub argv: &'static [&'static str],
    /// Why the family loads no MCP server at all (the roster says "not applicable").
    pub none: Option<&'static str>,
}

/// The counted axes a meter names (`harnesses.py:251`).
pub const COUNTS: &[&str] = &["requests", "all-input", "uncached-input", "output", "usd", "opaque"];
/// The meter kinds (`harnesses.py:253`).
pub const METER_KINDS: &[&str] = &["minute", "session", "weekly", "monthly", "other"];
/// Where a family's hook config is written (`harnesses.py:257`).
pub const HOOK_HOMES: &[&str] = &["claude-settings", "gemini-hooks", "devin-config", "cursor-hooks"];
/// How a family's agent may push (`harnesses.py:259`).
pub const PUSHES: &[&str] = &["agent", "person-request"];

/// One family's row: the generic adapter, with the fields its CLI differs in (`harnesses.py:359-398`).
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
    /// Where its hook config is written ([`HOOK_HOMES`]); None: a hookless CLI.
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
    /// The model ids a claude-proxy family serves.
    pub models: &'static [&'static str],
    /// The launcher this family's seats run behind, when the seat's process is that launcher and not the CLI.
    /// A row with a launcher serves only a record whose command runs it. In gen3 this is a regex; here it is a
    /// [`Launcher`] the port matches by hand.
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
    /// The reader of a seat's context fill from its CLI's own store, by its name in `vendorctx.READERS`.
    pub context: Option<&'static str>,
    /// The argv tail that has the CLI run a first prompt and stay interactive, `{prompt}` filled as one word.
    pub first_turn_argv: Option<&'static str>,
    /// Regex on the title of the limit DIALOG drawn over the composer (`harnesses.py` `wall_dialog`).
    pub wall_dialog: Option<&'static str>,
    /// Regex on the pane line printed when a turn finishes (`harnesses.py` `turn_end`).
    pub turn_end: Option<&'static str>,
    /// Regex on its pane's last rows: its CLI's input box with no turn under way, whatever the box holds. None for a CLI
    /// whose screen does not tell the two apart once the box holds text.
    pub no_turn: Option<&'static str>,
}

impl Family {
    /// Nothing but a pane line or a coordinator can wake a seat of this family (`harnesses.py:412-415`).
    pub fn hookless(&self) -> bool { self.turn == TURN_DRIVER && !(self.hooks.is_some() && self.wakes_itself == Some(true)) }

    /// Whether `agent_cmd` runs behind this row's launcher (True for a row that names none)
    /// (`harnesses.py:417-419`, the regex `launches`).
    pub fn launches(&self, agent_cmd: Option<&str>) -> bool {
        match self.launcher {
            None => true,
            Some(launcher) => launcher.matches(agent_cmd.unwrap_or("")),
        }
    }
}

/// A hand-written matcher for gen3's `pi` launcher regex `(?:^|[\s/])pi_local\.py\s+seat(?:\s|$)`
/// (`harnesses.py:594`). The crate carries no `regex`, so the one launcher grammar fleet ships is a
/// small predicate. A new launcher adds its predicate here beside it.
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

/// The runtime labels a claude seat's join reads (`harnesses.py:39-41`): (harness word, backend), by harness.
pub const RUNTIME_LABELS_NATIVE: &[(&str, &str)] =
    &[("FLEET_AGENT_HARNESS", "claude"), ("FLEET_MODEL_BACKEND", "native")];
/// The proxy transport's runtime labels (`harnesses.py:39-41`).
pub const RUNTIME_LABELS_PROXY: &[(&str, &str)] =
    &[("FLEET_AGENT_HARNESS", "claude"), ("FLEET_MODEL_BACKEND", "proxy")];
/// The vendor CLI transport's runtime labels (`harnesses.py:39-41`).
pub const RUNTIME_LABELS_VENDOR: &[(&str, &str)] =
    &[("FLEET_AGENT_HARNESS", VENDOR_CLI), ("FLEET_MODEL_BACKEND", VENDOR_CLI)];

const FAMILY_BASE: Family = Family {
    name: "", harness: VENDOR_CLI, cli: None, comms: &[], turn: TURN_DRIVER, hooks: None, acp: false,
    meters: &[], fold: None, port: None, compaction: "native", push: "agent", labels: &[],
    wakes_itself: None, mid_turn_input: false, models: &[], launcher: None,
    home_env: "XDG_CONFIG_HOME", own_session: None, exit_text: None, lost_regex: None,
    mcp: None, context: None, first_turn_argv: None, wall_dialog: None, turn_end: None, no_turn: None,
};
const FOLD_PORT_BASE: FoldPort = FoldPort {
    cv: None, window: None, resume: None, session_path: None, resume_argv: None,
    cv_id_prefix: None, cv_thinking: None, writer: None, session_store: None, session_entries: &[], mint_session: None,
};

/// The transport rows (`harnesses.py:515-519`). Each harness is a `Family` too, so a seat whose family has
/// no row of its own is served by its harness's.
pub static TRANSPORTS: &[Family] = &[
    Family { name: CLAUDE_NATIVE, harness: CLAUDE_NATIVE, turn: TURN_HOOKS, hooks: Some("claude-settings"), labels: RUNTIME_LABELS_NATIVE, first_turn_argv: Some("{prompt}"), ..FAMILY_BASE },
    Family { name: CLAUDE_PROXY, harness: CLAUDE_PROXY, turn: TURN_HOOKS, hooks: Some("claude-settings"), labels: RUNTIME_LABELS_PROXY, first_turn_argv: Some("{prompt}"), ..FAMILY_BASE },
    Family { name: VENDOR_CLI, labels: RUNTIME_LABELS_VENDOR, ..FAMILY_BASE },
];

// -- the family rows' static payloads (gen3 builds these inline; Rust needs a `'static` binding) ----

static AGY_METERS: &[Meter] = &[
    Meter { id: "5h", kind: "session", counts: "opaque", window_mins: Some(300), source: Some("vendorread"), limit: None },
    Meter { id: "weekly", kind: "weekly", counts: "opaque", window_mins: Some(10080), source: Some("vendorread"), limit: None },
];
static AGY_PORT: FoldPort = FoldPort {
    session_path: Some(r"/presence/([0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12})\.lock$"),
    resume_argv: Some("--conversation {session}"),
    session_store: Some("~/.gemini/antigravity-cli/conversations/{session}.db"),
    // What cv reads for one agy conversation (emberian/cv 963de452 cv-core harness/antigravity.rs: select_brain_log,
    // sqlite_files, read_pbtxt_title): its brain (logs/transcript*.jsonl, their chunks, overview.txt, subagents, swarm), its
    // store and the store's SQLite sidecars, and its title. The store's shared conversation_summaries.db, which every
    // live agy rewrites, stays out: cv refuses a source that changes under it.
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
    resume_argv: Some("--session {session}"),
    // opencode2's id is chosen at launch and no hook reports it: fleet mints one so the record can name it.
    mint_session: Some("ses_{id}"),
    ..FOLD_PORT_BASE
};
/// OpenCode turn footer (`Build · <model> · 1.2s`), including a wrapped head (`Build · <model> ·`
/// at row end or before a neighbour column) (gen3 71e92e5be2e2 + 71b0463bda23).
const OPENCODE_TURN_END: &str = r"^\s*[A-Z][\w-]* · [^·]+ ·(?:\s*\d|\s*$|\s{2,})";
/// OpenCode's input box (its `┃` rows and the `╹` edge under them) and, as the screen's last row, its folder: the place its
/// spinner and `esc interrupt` take while a turn runs or is tried again. A row that counts running subagents (`↓`) is none.
/// Captured 12-15 on its TUI 1.18.35, idle, typed into and mid-turn, at 48, 89 and 148 columns (crate::cliprompt's tests).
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

// Grok Build (`grok`) (gen3 `harnesses.py` grok row, hotfix 84ae53e67593; measured 12-04 on grok 2.0.9).
static GROK_METERS: &[Meter] = &[
    Meter { id: "weekly", kind: "weekly", counts: "opaque", window_mins: Some(7 * 24 * 60), source: Some("scripts/orca_seat.py"), limit: None },
];
static GROK_PORT: FoldPort = FoldPort {
    session_path: Some(r"\.grok/agent-host/session-leases/([0-9a-fA-F-]{36})\.lock$"),
    resume_argv: Some("--resume {session}"), ..FOLD_PORT_BASE
};
static GROK_MCP: McpSource = McpSource { files: &["~/.claude.json"], argv: &[], none: None };

/// THE FAMILY ROWS, keyed by the word a record names (`harnesses.py:523-629`).
pub static FAMILIES: &[Family] = &[
    Family {
        name: "agy", cli: Some("agy"), hooks: Some("gemini-hooks"), acp: true, meters: AGY_METERS,
        port: Some(AGY_PORT), wakes_itself: Some(true), mcp: Some(AGY_MCP), context: Some("agy"),
        first_turn_argv: Some("--prompt-interactive {prompt}"), ..FAMILY_BASE
    },
    Family {
        name: "devin", cli: Some("devin"), hooks: Some("devin-config"), acp: true, meters: DEVIN_METERS,
        port: Some(DEVIN_PORT), wakes_itself: Some(false), mid_turn_input: true, exit_text: Some("/exit"),
        lost_regex: Some(r"Agent connection lost|Devin crashed\. Send a message to attempt recovery"),
        mcp: Some(DEVIN_MCP), context: Some("devin"), first_turn_argv: Some("-- {prompt}"), ..FAMILY_BASE
    },
    // OpenCode v2 (`opencode2`, 2.4.4; gen3 530a6eacd021, 1b0223027626, 71e92e5be2e2, 71b0463bda23).
    Family {
        name: "opencode", cli: Some("opencode"), comms: &["opencode", "opencode2"], port: Some(OPENCODE_PORT), wakes_itself: Some(false),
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
    // Grok Build (`grok`) (gen3 84ae53e67593; measured 12-04 on grok 2.0.9). That row left `hooks`
    // unset because a grok turn was unmeasured, so the wake stays the pane (`hookless`). The prompt
    // home is the user's Claude settings: grok loads those hooks and does not run Cursor's hooks.json
    // (12-11 `grok inspect`). `fleet seat start` refuses a family that declares none.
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

/// The process comm a vendor-cli record runs: `process`, else `cli`, else the binary basename in
/// `agent_cmd`, else None (`procs.py:50-86`).
///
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

/// The comms that are a shell or wrapper, never the agent (`procs.py:37`).
const SHELL_COMMS: &[&str] = &[
    "sh", "bash", "dash", "zsh", "fish", "ksh", "env", "exec", "timeout", "nohup", "nice", "cd",
];

/// `\A[A-Za-z_][A-Za-z0-9_]*=` (`procs.py:38`).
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

/// The last `&&`/`||`/`;`-separated segment of a shell line (`procs.py:60`).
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

/// The family that serves a seat record (`harnesses.py:632-668`): its CLI's row, else its `family`
/// word's row, else (a vendor CLI seat) the row whose `cli` is the process its command runs or whose
/// `launcher` its command runs, else the row whose `models` names the record's model, else its
/// harness's transport row, else the generic vendor CLI row for a record that names a `cli` the table
/// has no row for.
pub fn family_of(record: &serde_json::Map<String, serde_json::Value>) -> Option<&'static Family> {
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

/// Whether a seat of this harness runs no fleet hook host, so nothing but a pane line can wake it
/// (`harnesses.py:169-181`).
///
/// A hookless seat is a KNOWN state, not an unreadable one: it is alive and simply has no self-wake.
/// A harness whose turn source is its hooks is hooked; a vendor-cli seat is hooked when the family row
/// serving its record runs fleet's hooks and wakes itself (`Family::hookless`: agy, pi).
pub fn hookless(harness: &str, record: Option<&serde_json::Map<String, serde_json::Value>>) -> bool {
    if turn_source(harness) != TURN_DRIVER { return false; }
    let mut owned = serde_json::Map::new();
    if let Some(record) = record { owned = record.clone(); }
    owned.insert("harness".to_owned(), serde_json::Value::String(harness.to_owned()));
    match family_of(&owned) {
        None => true,
        Some(row) => row.hookless(),
    }
}

/// The names a seat's beacon recipe (`beacons.arm_recipes`, [`crate::wake::waiters::beacon_arm`]) is looked up by, most
/// specific first: its family's (`agy`, `morph-kimi`, `claude-native`), then its harness (`vendor-cli`, `claude-proxy`).
pub fn arm_names(record: &serde_json::Map<String, serde_json::Value>) -> Vec<String> {
    let mut names: Vec<String> = family_of(record).map(|f| f.name).filter(|n| !n.is_empty()).map(str::to_owned).into_iter().collect();
    if let Some(harness) = record.get("harness").and_then(serde_json::Value::as_str).filter(|h| !h.is_empty()) {
        if !names.iter().any(|n| n.eq_ignore_ascii_case(harness)) {
            names.push(harness.to_owned());
        }
    }
    names
}

/// The family's resume port (gen3 `harnesses.resume_port`), when it declares a `resume_argv`.
pub fn resume_port(record: &serde_json::Map<String, serde_json::Value>) -> Option<FoldPort> {
    family_of(record).and_then(|f| f.port).filter(|p| p.resume_argv.is_some())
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

/// Literal absolute `HOME=` proved from a direct local `/bin/sh -c` launch line (gen3 `6a3bc460`).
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

/// Whether the family's own store holds `start.session`: `Some(true)` present, `Some(false)` PROVED ABSENT, `None` UNKNOWN (`14e124b2`/`6a3bc460`).
pub fn stored_session(record: &serde_json::Map<String, serde_json::Value>, start: &Start) -> Option<bool> {
    let pattern = resume_port(record)?.session_store?;
    let session = start.session.as_deref().filter(|s| !s.is_empty() && !matches!(*s, "." | "..") && !s.contains(['/', '\0']))?;
    let replaced = pattern.replace("{session}", session);
    let full = if let Some(tail) = replaced.strip_prefix("~/") {
        std::path::PathBuf::from(local_store_home(start, family_of(record).and_then(|f| f.cli))?).join(tail)
    } else if replaced.starts_with('/') { std::path::PathBuf::from(replaced) } else { return None; };
    let (parent, want) = (full.parent()?, full.file_name()?);
    for entry in std::fs::read_dir(parent).ok()? {
        if entry.ok()?.file_name() == want { return Some(true); }
    }
    Some(false)
}

/// The `(--config-dir, DIR)` paths a pi seat's launcher line names (gen3 harnesses.py `_pi_launch_paths`):
/// `pi_local.py seat [--pi PI] [--config-dir D] RECIPE DIR [PI ARGS...]`, read by the launcher's own grammar so a pi
/// argument after DIR is never taken for it; each path is None unless it is an absolute path with no NUL.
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

fn pi_run_dir(agent_cmd: &str) -> Option<String> { pi_launch_paths(agent_cmd).and_then(|(_, run)| run) }

/// The `--config-dir` a pi seat's launcher line names (gen3 harnesses.py `_pi_launch_paths`, the first half),
/// when the record runs `pi_local.py seat` and names an absolute path.
pub fn pi_config_dir(record: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    if record.get("harness").and_then(serde_json::Value::as_str) != Some(VENDOR_CLI) { return None; }
    if family_of(record).and_then(|f| f.launcher) != Some(Launcher::PiLocal) { return None; }
    record.get("agent_cmd").and_then(serde_json::Value::as_str).and_then(pi_launch_paths).and_then(|(cfg, _)| cfg)
}

/// The session file a seat's launcher keeps and resumes (`Family::own_session`, a pi seat), or why its launch line names
/// none; None for every other seat, which keeps no such file.
pub fn own_session_file(record: &serde_json::Map<String, serde_json::Value>) -> Option<Result<std::path::PathBuf, String>> {
    if record.get("harness").and_then(serde_json::Value::as_str) != Some(VENDOR_CLI) { return None; }
    let (kept, Launcher::PiLocal) = family_of(record).and_then(|f| Some((f.own_session?, f.launcher?)))?;
    let run_dir = record.get("agent_cmd").and_then(serde_json::Value::as_str).and_then(pi_run_dir);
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

/// The session a seat whose family's launcher keeps and resumes its own session file (`Family::own_session`, a pi seat)
/// lands on at its next start: the id in that file's header line (gen3 harnesses.py `own_session`). `(None, None)` for every
/// other seat, which keeps no such file; `(None, Some(why))` when the file is there to read and does not say.
pub fn own_session(record: &serde_json::Map<String, serde_json::Value>) -> (Option<String>, Option<String>) {
    use std::io::{BufRead, Read};
    let path = match own_session_file(record) {
        None => return (None, None),
        Some(Err(why)) => return (None, Some(why)),
        Some(Ok(path)) => path,
    };
    let mut head = String::new();
    // A fold leaves session.jsonl a link to the folded file (gen3 fleetd/pisession.py rotate), so this opens through it, as gen3's
    // open() does, and reads only the header line; a read that fails refuses the resume, never opens it.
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

/// Whether the byte at `at` is escaped by an odd run of backslashes before it (`driver.py:189-194`).
fn is_escaped(text: &str, at: usize) -> bool {
    let bytes = text.as_bytes();
    let mut run = 0;
    while at > run && bytes[at - run - 1] == b'\\' { run += 1; }
    run % 2 == 1
}

/// `shlex.split(s)` in posix mode with `comments=''` and `whitespace_split=True` — the split gen3 uses
/// for every launch line and `agent_cmd` (`harnesses.py`, `driver.py`, `procs.py`). The crate carries no
/// `shlex`, so this is the state machine, hand-coded. An unterminated quote is an `Err` exactly as
/// `shlex` raises `ValueError` (callers fall back the same way gen3 does).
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

/// `shlex.quote(s)` (`harnesses.py:134`, `Start::line`, `_fill`): empty stays `''`; a string of only
/// `\w@%+=:,./-` stays bare; anything else is single-quoted with embedded `'` as `'"'"'`.
pub fn quote(text: &str) -> String {
    if text.is_empty() { return "''".to_owned(); }
    let safe = !text.is_empty()
        && text.chars().all(|c| {
            c.is_ascii_alphanumeric() || c == '_' || "@%+=:,./-".contains(c)
        });
    if safe { return text.to_owned(); }
    format!("'{}'", text.replace('\'', "'\"'\"'"))
}

/// `shlex.join(argv)` (`harnesses.py:141`): every word quoted, joined by one space.
pub fn join(words: &[String]) -> String { words.iter().map(|w| quote(w)).collect::<Vec<_>>().join(" ") }

// -- the kill order (`slicelimits.py:276-316`) ------------------------------------------------------

/// The two setting keys the kill order reads (`slicelimits.py:122-123`).
pub const OOM_TOOL_KEY: &str = "slicelimits.oom_score_adj_tool";
/// The harness key.
pub const OOM_HARNESS_KEY: &str = "slicelimits.oom_score_adj_harness";
/// The kernel's range (`slicelimits.py:130`).
pub const OOM_RANGE: (i64, i64) = (-1000, 1000);
/// The shipped values a refused order falls back to (`slicelimits.py:292`).
pub const OOM_TOOL_DEFAULT: i64 = 900;
/// The shipped harness value.
pub const OOM_HARNESS_DEFAULT: i64 = 100;

/// The kill order when a line is hit (`slicelimits.py:276-312`): `(tool, harness)`.
///
/// A TOOL dies first and a SEAT HARNESS last, so the harness that would relaunch survives its own tools'
/// hoard. A value outside the kernel range, or a tool that does not outrank the harness, refuses the
/// WHOLE order to its shipped values by name — never re-sorted silently.
///
/// THE CONSUMER POLICY (the ruling). The start site (`harnesses.py:150-162` `oom_prefix`) reads through
/// `oom_value`, which reads through `oom_order`, and CATCHES `(KeyError, LookupError, TypeError,
/// ValueError)` to write nothing. So an ABSENT key and an UNREADABLE key both yield NO prefix; the
/// shipped 900/100 defaults are the OTHER write sites' path (a lookup that returns None for absent). Both
/// gen3 actions survive here as [`oom_value_opt`].
pub fn oom_order(lookup: &dyn Fn(&str) -> Option<i64>) -> (i64, i64) {
    let mut tool = OOM_TOOL_DEFAULT;
    let mut harness = OOM_HARNESS_DEFAULT;
    for (slot, key, default) in [
        (&mut tool, OOM_TOOL_KEY, OOM_TOOL_DEFAULT),
        (&mut harness, OOM_HARNESS_KEY, OOM_HARNESS_DEFAULT),
    ] {
        match lookup(key) {
            None => *slot = default,
            Some(value) if OOM_RANGE.0 <= value && value <= OOM_RANGE.1 => *slot = value,
            Some(_) => *slot = default,
        }
    }
    if tool > harness {
        (tool, harness)
    } else {
        // Refused the order: a tool must outrank the seat harness (`slicelimits.py:306-309`).
        (OOM_TOOL_DEFAULT, OOM_HARNESS_DEFAULT)
    }
}

/// The oom_score_adj a harness writes THROUGH the order, or None when gen3 would write nothing
/// (`slicelimits.py:314-316` + the `oom_prefix` exception handler at `harnesses.py:150-162`).
///
/// gen3's start site passes `home.setting`, which RAISES on an absent key, so the whole prefix is `""`
/// whenever either key is absent — the 900/100 defaults are not reached from here. An unreadable home
/// raises too, but as `SettingsNotBound` (an OSError) that the handler does NOT catch, so the start
/// aborts. The two stay apart here: `Absent` is `Ok(None)` (no prefix), `Unreadable` is an `Err`
/// naming the key and why, which the start refuses on.
pub fn oom_value_opt(kind: &str, settings: &dyn Settings) -> Result<Option<i64>, Error> {
    let tool = match settings.setting(OOM_TOOL_KEY) {
        Lookup::Value(v) => v.as_i64(),
        Lookup::Absent => return Ok(None),
        Lookup::Unreadable(why) => return Err(Error::unreadable(format!("{OOM_TOOL_KEY}: {why}"))),
    };
    let harness = match settings.setting(OOM_HARNESS_KEY) {
        Lookup::Value(v) => v.as_i64(),
        Lookup::Absent => return Ok(None),
        Lookup::Unreadable(why) => return Err(Error::unreadable(format!("{OOM_HARNESS_KEY}: {why}"))),
    };
    let (Some(tool), Some(harness)) = (tool, harness) else {
        return Ok(None);
    };
    let order = oom_order(&|key| match key {
        OOM_TOOL_KEY => Some(tool),
        OOM_HARNESS_KEY => Some(harness),
        _ => None,
    });
    Ok(match kind {
        "tool" => Some(order.0),
        "harness" => Some(order.1),
        _ => None,
    })
}

// -- what a pane host needs (`harnesses.py:104-162`) ------------------------------------------------

/// What a pane host needs: nothing here reaches a host until a verb says to (`harnesses.py:104-123`).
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
    /// The selector in the actual command after any one-off override.
    pub antigravity_model: Option<String>,
}

/// POSIX portable environment variable name (`[A-Za-z_][A-Za-z0-9_]*`), shared by shell launch
/// lines, in-place exec specs, and adopted record env/unset filters.
pub fn valid_env_name(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_alphabetic() || b == b'_')
        && bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

impl Start {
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

    /// The one shell line a pane runs, which is also what `--print` shows (`harnesses.py:125-141`). The
    /// stamp names are unset, then the seat's env set, sorted.
    ///
    /// THE KILL ORDER (11-10): the harness writes its own `oom_score_adj` before it execs, so when a
    /// memory line is hit the kernel ends a tool first and the harness LAST. The value comes through
    /// [`oom_value_opt`] when a [`Settings`] is bound; with none, nothing is written. An oom setting
    /// the reader could not read refuses the line (gen3's start aborted on it), never renders as none.
    pub fn line(&self, settings: Option<&dyn Settings>) -> Result<String, Error> {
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
            // The shell's own value stays behind ours (`harnesses.py:135-137`).
            pairs.push_str(&format!(" {name}={}:\"${name}\"", quote(value)));
        }
        if let Some(prefix) = &self.path_prefix {
            // The shell expands the caller's PATH behind the seat's own directory (`harnesses.py:138-140`).
            pairs.push_str(&format!(" PATH={}:\"$PATH\"", quote(prefix)));
        }
        Ok(format!(
            "{}exec env {} {} {}",
            self.oom_prefix(settings)?,
            unset,
            pairs,
            join(&self.argv)
        ))
    }

    /// The shell words that set this harness's oom_score_adj, or `""` when no reader is bound
    /// (`harnesses.py:150-162`). An unreadable oom key is an `Err` the start refuses on.
    pub fn oom_prefix(&self, settings: Option<&dyn Settings>) -> Result<String, Error> {
        let Some(settings) = settings else {
            return Ok(String::new());
        };
        match oom_value_opt("harness", settings)? {
            Some(value) => Ok(format!("echo {value} >/proc/$$/oom_score_adj 2>/dev/null; ")),
            None => Ok(String::new()),
        }
    }

    /// The env an in-place exec sets, with PATH the seat's directory ahead of the caller's
    /// (`harnesses.py:143-148`), filtered through [`valid_env_name`] identically to [`Start::line`].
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

/// The setting that selects the sandbox posture (`sandbox.py:20`).
pub const SANDBOX_MODE_KEY: &str = "seats.sandbox_mode";
/// The accepted postures (`sandbox.py:21`).
pub const SANDBOX_MODES: &[&str] = &["off", "auto", "bwrap"];
/// The host trees a sandbox re-exposes read-only (`sandbox.py:23`).
pub const SYSTEM_PATHS: &[&str] = &["/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt", "/nix", "/run/systemd/resolve"];
/// The env names whose absolute value is a writable scratch dir (`sandbox.py:24`).
pub const SCRATCH_ENV_KEYS: &[&str] = &["TMPDIR", "CLAUDE_CODE_TMPDIR", "FAB_SCRATCH_DIR", "FAB_CACHE_DIR", "npm_config_cache"];

const STAGE_TMPFS: u8 = 0;
const STAGE_RW: u8 = 1;
const STAGE_RO: u8 = 2;

/// The filesystem facts `build_bwrap_argv` needs. gen3 calls `os.path` / `os.readlink` directly; the
/// port takes them through this seam so a test pins a host shape and the argv is deterministic, the same
/// way gen3 injects `which`/`platform` into `resolve_bwrap` (`sandbox.py:60`).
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
    /// `os.listdir`, or None when the directory will not read (`driver.py:40-43`).
    fn list_dir(&self, path: &str) -> Option<Vec<String>>;
}

/// The host's own filesystem behind [`Fs`]: what a real start's sandbox reads (gen3 calls `os.path` directly).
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

/// Search at the command's cwd, not the front's. A slash in argv[0] names a path, even if it is relative.
fn executable_on_path(name: &str, path: &std::ffi::OsStr, cwd: &std::path::Path) -> Option<std::path::PathBuf> {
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

/// `os.path.expanduser` + `abspath` + `normpath`, or None for an empty path (`sandbox.py:34-38`).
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

/// `path.strip("/").split("/")` depth (`sandbox.py:41-44`).
fn depth(path: &str) -> usize {
    let stripped = path.trim_matches('/');
    if stripped.is_empty() {
        0
    } else { stripped.split('/').count() }
}

/// Read `seats.sandbox_mode`, defaulting to `"off"` when absent (`sandbox.py:46-57`).
///
/// THE CONSUMER POLICY (the ruling). gen3 raises `SandboxUnavailable("unsupported ...")` for a value
/// outside [`SANDBOX_MODES`], and returns `"off"` for a home that raises `(KeyError, LookupError,
/// AttributeError)` — an ABSENT key became `"off"`. An unreadable home raised `SettingsNotBound`
/// (an OSError), which gen3 does NOT catch, so the start aborted. Gen5 keeps the three apart in the
/// reader ([`Lookup`]) and acts on each here: `Absent` gives gen3's `"off"`; `Unreadable` is an
/// `Err` naming the key and why (the start refuses, as gen3's abort did); a `Value` outside the
/// modes is `Err(SandboxUnavailable)` with gen3's exact sentence. A silent fallback for a value
/// that READ but is wrong would be the collapse gen3 avoids.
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

/// `sandbox.py:30`'s `SandboxUnavailable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SandboxUnavailable(pub String);

impl std::fmt::Display for SandboxUnavailable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) }
}

impl std::error::Error for SandboxUnavailable {}

/// Return the `bwrap` executable path when sandboxing is active, or None when off (`sandbox.py:60-75`).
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

/// `(rw_dirs, ro_paths)` for a checkout or linked git worktree's metadata and hooks (`sandbox.py:78-121`).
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

/// The inputs to [`build_bwrap_argv`], mirroring gen3's keyword arguments (`sandbox.py:124-137`). Owned,
/// so a caller can build one per start without threading lifetimes.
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

/// Register one mount, keyed by normalized destination; `/`, `/dev`, `/proc` and `/tmp` are never
/// mounted (`sandbox.py:161-165`). A writable (`STAGE_RW`) mount never overwrites a protected
/// (`STAGE_TMPFS` or `STAGE_RO`) mount at the same destination.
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

/// Construct a prefix-ordered `bwrap ... -- <argv>` command (`sandbox.py:124-250`), enforcing the
/// protected-root invariant for every writable mount. Violating writable mounts are omitted so
/// direct callers can never clobber or punch through a protected mask.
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

    // A SYMLINKED SOCKET IS MOUNTED BY ITS DIRECTORY, NOT ITS OWN PATH (11-25) (`sandbox.py:204-226`).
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

/// The tail of [`build_bwrap_argv`]: sort the mounts shallowest-first and emit (`sandbox.py:239-250`).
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

/// Wrap a seat's `argv` per `seats.sandbox_mode`, or return it unchanged when off (`sandbox.py:253-283`).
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

// -- the name/family↔model guard (`namedmodel.py`) --------------------------------------------------

/// `<glob>=<model>,<model>` words (`namedmodel.py:19`).
pub const MODELS_BY_NAME_KEY: &str = "seat.models_by_name";
/// The window suffix, not part of a model's identity (`namedmodel.py:20`).
pub const MODEL_WINDOW_SUFFIX_KEY: &str = "seat.model_window_suffix";
/// Extra upstream models added per family glob (`proxy.config_extra_models`, hotfix `c8a7a4f038f5`).
pub const PROXY_EXTRA_MODELS_KEY: &str = "proxy.config_extra_models";
/// Per-seat compaction window overrides and their ceiling (`9e5adc01890b`).
pub const SEAT_WINDOWS_KEY: &str = "compaction.seat_windows";
pub const WINDOW_CAP_KEY: &str = "seat.window_cap";
pub const MIN_WINDOW_TOKENS: i64 = 100_000;
pub const DEFAULT_WINDOW_CAP: i64 = 4_000_000;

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

/// Names a `seat.env` word may never set (`harnesses.py` `OWNED + STRIPPED + SCRUBBED + (ROLE_ENV, SECURE_STORE_ENV,
/// MCP_TIMEOUT_ENV)`): this tree computes or strips each. FAB_HOME is gen5's beside FLEET_HOME: every start computes it.
pub const SEAT_ENV_REFUSED: &[&str] = &[
    "CLAUDE_CONFIG_DIR", "FLEET_CHAT_NAME", "FLEET_SEAT_HARNESS", "FLEETD_KEY_FILE", "FLEETD_SOCK", "FLEET_STATE_ROOT", "FLEET_HOME", "FAB_HOME", "PATH",
    "ANTHROPIC_BASE_URL", "ANTHROPIC_AUTH_TOKEN", "FLEET_MODEL_BACKEND", "FLEET_CHAT_ROOM", "FLEET_RESTORE_LAUNCH",
    "FLEET_AGENT_HARNESS", "FLEET_NATIVE_SOCK",
    "CLAUDE_CODE_CHILD_SESSION", "CLAUDE_CODE_SESSION_ID", "CLAUDE_CODE_BRIDGE_SESSION_ID", "ANTHROPIC_API_KEY",
    "FLEET_FOLLOW_ACCOUNT", "FLEET_WORK_INTEGRATOR", "FAB_WORK_INTEGRATOR", "MELD_WORK_INTEGRATOR",
    "FLEET_SEAT_ROLE", "CLAUDE_SECURESTORAGE_CONFIG_DIR", "MCP_TOOL_TIMEOUT",
];

/// The census's family label (gen3 `tokensource.FAMILY_ENV`): the family a start carries and `seat.env` keys on.
pub const FAMILY_ENV: &str = "FLEET_MODEL_FAMILY";
/// The credential store rides with a native seat's config home (gen3 `harnesses.py` `SECURE_STORE_ENV`).
pub const SECURE_STORE_ENV: &str = "CLAUDE_SECURESTORAGE_CONFIG_DIR";
/// The adopted compaction percentage a proxy start sheds (gen3 `_claude_env`).
pub const PCT_ENV: &str = "CLAUDE_AUTOCOMPACT_PCT_OVERRIDE";
/// Feedback about fleet never leaves fleet (gen3 `harnesses.py` `FEEDBACK_PAIR`): both claude harnesses set it.
pub const FEEDBACK_PAIR: [(&str, &str); 2] = [("DISABLE_FEEDBACK_COMMAND", "1"), ("DISABLE_BUG_COMMAND", "1")];

/// The record's adopted launch words a claude start carries (gen3 `harnesses.py` `_claude_env` over `launch_env`): every
/// string value except a name this tree computes, strips or scrubs, the role marker and the secure store
/// ([`SEAT_ENV_REFUSED`]); MCP_TOOL_TIMEOUT alone rides, as gen3's adopted words let it. gen3 let the stripped session
/// and API-key names through here too; they are unset on every start, so carrying them would contradict that unset.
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

/// Extra-model `(name, alias)` rows for `named` families whose glob matches via [`fnmatch_case`] (`c8a7a4f038f5`).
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

/// Last in-range `[MIN_WINDOW_TOKENS, cap]` override for `seat` in `compaction.seat_windows` (`9e5adc01890b`).
pub fn seat_window_override(words: &[String], seat: &str, cap: i64) -> Option<i64> {
    words.iter().filter_map(|w| w.split_once('='))
        .filter(|(who, _)| *who == seat)
        .filter_map(|(_, v)| parse_py_int(v).filter(|n| (MIN_WINDOW_TOKENS..=cap).contains(n)))
        .next_back()
}

/// Replace `seat`'s words in `compaction.seat_windows` (`window.py` `set_window_word`).
pub fn set_window_word(words: &[String], seat: &str, tokens: Option<i64>) -> Vec<String> {
    let mut kept: Vec<String> = words.iter().filter(|w| w.split_once('=').map(|(who, _)| who != seat).unwrap_or(true)).cloned().collect();
    if let Some(n) = tokens { kept.push(format!("{seat}={n}")); }
    kept
}

/// `[(glob, (model, ...))]` from `<glob>=<model>,<model>` words, in order; a malformed word is skipped
/// (`namedmodel.py:23-31`).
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

/// `model[:-len(suffix)]` when it ends in the suffix, else `model` (`namedmodel.py:34-35`).
fn bare(model: &str, suffix: &str) -> String {
    if !suffix.is_empty() && model.ends_with(suffix) {
        model[..model.len() - suffix.len()].to_owned()
    } else { model.to_owned() }
}

/// `fnmatch.fnmatchcase(name, pattern)` — `*`, `?`, `[seq]`, `[!seq]` (case-sensitive) (`namedmodel.py:46`).
pub fn fnmatch_case(name: &str, pattern: &str) -> bool {
    fn go(name: &[char], pat: &[char]) -> bool {
        if pat.is_empty() { return name.is_empty(); }
        match pat[0] {
            '*' => {
                // `*` matches any run (including empty).
                if go(name, &pat[1..]) { return true; }
                !name.is_empty() && go(&name[1..], pat)
            }
            '?' => !name.is_empty() && go(&name[1..], &pat[1..]),
            '[' => {
                if name.is_empty() { return false; }
                let (matched, consumed) = match_class(name[0], &pat[1..]);
                match consumed {
                    Some(rest) => matched && go(&name[1..], rest),
                    None => name[0] == '[' && go(&name[1..], &pat[1..]),
                }
            }
            other => !name.is_empty() && name[0] == other && go(&name[1..], &pat[1..]),
        }
    }
    let name: Vec<char> = name.chars().collect();
    let pat: Vec<char> = pattern.chars().collect();
    go(&name, &pat)
}

/// Match one char against a `[...]` class; returns (matched, remaining pattern after `]`), or (false, None)
/// when the class is unterminated (fnmatch treats a lone `[` literally).
fn match_class(c: char, pat: &[char]) -> (bool, Option<&[char]>) {
    let negate = matches!(pat.first(), Some('!') | Some('^'));
    let mut i = if negate { 1 } else { 0 };
    let mut matched = false;
    let mut first = true;
    while i < pat.len() {
        if pat[i] == ']' && !first {
            let ok = if negate { !matched } else { matched };
            return (ok, Some(&pat[i + 1..]));
        }
        first = false;
        // A range `a-b`.
        if i + 2 < pat.len() && pat[i + 1] == '-' && pat[i + 2] != ']' {
            if pat[i] <= c && c <= pat[i + 2] { matched = true; }
            i += 3;
        } else {
            if pat[i] == c { matched = true; }
            i += 1;
        }
    }
    (false, None)
}

/// The seat/family names this record's name maps to, with their globs (`namedmodel.py:45-55`:
/// `table(home.setting(KEY))`).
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
    // gen3 reads the suffix with `str(home.setting(SUFFIX_KEY) or "")` (`namedmodel.py:43`) and NEVER
    // catches: an unreadable home raised there and blocked the start. So an ABSENT suffix is the benign
    // `""`, but an UNREADABLE one is [`Error::Unreadable`] — folding it to `""` would proceed where gen3
    // stopped, the collapse the ruling forbids.
    let suffix = match settings.setting(MODEL_WINDOW_SUFFIX_KEY) {
        Lookup::Value(v) => v.as_str().map(str::to_owned).unwrap_or_default(),
        Lookup::Absent => String::new(),
        Lookup::Unreadable(why) => return Err(Error::unreadable(why)),
    };
    Ok((name_table(&words), suffix))
}

/// None when `model` may launch on the seat `record` names, else one line naming the seat, the word and
/// both models (`namedmodel.py:38-54`).
///
/// THE CONSUMER POLICY (the ruling). gen3 reads `home.setting(KEY)` directly; an absent key returns
/// `()` from the shipped default and an unreadable home raises. This reader never collapses: an
/// unreadable name table is [`Error::Unreadable`] — the guard cannot know whether the launch is allowed,
/// so it says so instead of allowing. An ABSENT table is legitimately empty (no name is bound), so it
/// allows, matching gen3's `table(())` = `[]`.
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

/// The models the seat's name or family maps to, bare and sorted (`namedmodel.py:70-78`).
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

/// Every `--model` value in launch words, before the positional separator (`namedmodel.py:57-67`).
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

// -- reading a word-list setting (`harnesses.py:213-218`, `paidgate.py:157-158`) ---------------------

/// A settings word list (`harnesses.py:213-218` `_words`, `paidgate.py:157-158` `_words`).
///
/// THE CONSUMER POLICY (the ruling). gen3 returns `()` for a `KeyError`/`LookupError` (absent) AND for a
/// home that would not read. The two are different facts here: `Absent` yields `Ok(vec![])` (gen3's
/// benign empty), while `Unreadable` yields `Err(Error::Unreadable)` — a list the reader could not read
/// is not a list with nothing in it. `harnesses.py:218` also drops the literal word `"none"`;
/// `paidgate.py:157-158` does not. `drop_none` names which.
pub fn word_list(settings: &dyn Settings, key: &str) -> Result<Vec<String>, Error> { words_from(settings, key, true) }

/// [`word_list`] with gen3's "a `none` word is no word" rule switched by `drop_none`
/// (`harnesses.py:218` drops it; `paidgate.py:157-158` keeps every truthy word).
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

/// The value of `word`'s `<word>=<value>` entry in the words setting `key` (last wins), else None
/// (`harnesses.py:221-228`).
pub fn keyed(settings: &dyn Settings, key: &str, word: &str) -> Result<Option<String>, Error> {
    let mut found = None;
    for entry in word_list(settings, key)? {
        if let Some((name, value)) = entry.split_once('=') {
            if name.trim() == word && !value.trim().is_empty() { found = Some(value.trim().to_owned()); }
        }
    }
    Ok(found)
}

/// A seat's pane wall regex (gen3 `harnesses.wall_regex`).
pub fn wall_regex(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn Settings) -> Result<Option<String>, Error> {
    let fam = family_of(record);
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

/// A known vendor CLI's configured reset zone (`seats.vendor_reset_zone`, gen3 7193cbf61162 + 71e92e5be2e2).
pub fn wall_zone(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn Settings) -> Result<Option<String>, Error> {
    let Some(cli) = family_of(record).filter(|f| f.harness == VENDOR_CLI).and_then(|f| f.cli) else { return Ok(None); };
    Ok(crate::health::vendor_zone(cli, &word_list(settings, "seats.vendor_reset_zone")?))
}

/// The named key that closes a modal CLI's limit dialog (`seats.vendor_cli_dismiss_key`, gen3 1b0223027626).
pub fn dismiss_key(record: &serde_json::Map<String, serde_json::Value>, settings: &dyn Settings) -> Result<Option<String>, Error> {
    let Some(fam) = family_of(record).filter(|f| f.wall_dialog.is_some()) else { return Ok(None); };
    match record.get("cli").and_then(|v| v.as_str()).filter(|s| !s.is_empty()).or(fam.cli) {
        Some(cli) => keyed(settings, "seats.vendor_cli_dismiss_key", cli),
        None => Ok(None),
    }
}

/// The pane line regex a seat's CLI prints when a turn finishes (`Family::turn_end`), or None.
pub fn turn_end(record: &serde_json::Map<String, serde_json::Value>) -> Option<&'static str> {
    family_of(record).and_then(|f| f.turn_end)
}

// -- the vendor CLI catalog fill (`harnesses.py` `Family.catalog`, gen3 d1c5482762 task/13447) ----------------------

/// Where a catalog vendor CLI is installed (`seats.vendor_cli_bin`): one `<cli>=<path>` word, filled as `{bin}` into its
/// launch line and login check, a leading `~/` read as the Home's user's. OpenCode v2 ships at
/// `~/.local/opt/opencode-<ver>/opencode`, so a fresh install runs the binary where it was put, never a hand-made link.
pub const VENDOR_BIN_KEY: &str = "seats.vendor_cli_bin";

/// The record fields a catalog CLI supplies (gen3 `VENDOR_CLI_KEYS`, `VENDOR_CLI_SHELL`): field, words key, whether the
/// value is a shell line whose slots are filled.
pub const VENDOR_CLI_KEYS: &[(&str, &str, bool)] = &[
    ("agent_cmd", "seats.vendor_cli_cmd", true),
    ("require_cmd", "seats.vendor_cli_login_check", true),
    ("login_hint", "seats.vendor_cli_login_hint", false),
    ("limit_regex", "seats.vendor_cli_limit_regex", false),
    ("usage_cmd", "seats.vendor_cli_usage_cmd", true),
];

/// The slots a catalog shell line names (gen3 `_SLOT`).
pub const SLOTS: &[&str] = &["model", "repo", "worktree", "room", "seatdir", "globaldir", "bin"];

/// The Home folders a catalog line's slots are rendered from: the seats root (`{seatdir}` is the seat's folder under
/// it), the fleet's `_global` (`{globaldir}`), and the user home a `~/` install path is read against.
pub struct CatalogHome<'a> {
    pub seats_root: &'a std::path::Path,
    pub global_dir: &'a std::path::Path,
    pub user_home: &'a std::path::Path,
}

/// gen3 `_fill`: every [`SLOTS`] slot replaced by its value shell-quoted (an absent one is `''`); any other brace stays.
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

/// gen3 `Family.catalog`: the record with every field its catalog CLI supplies filled in ([`VENDOR_CLI_KEYS`]) and its
/// model chosen (the spawn's, the record's, else `seats.vendor_cli_model`). A record with no `cli` comes back as it is;
/// a field the record carries wins; a CLI word that is no catalog word, a CLI with no launch line and no record
/// `agent_cmd`, no model, or a model outside `seats.vendor_cli_model_regex` is Refused.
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
        ("seatdir", Some(crate::record::seat_dir(home.seats_root, &seat)?.display().to_string())),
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
    Ok(out)
}

/// The launch-line guard: refused when the launch line's model is outside the model the seat's name or
/// family names (`harnesses.py:247-257`).
///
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

/// The families whose tokens are metered on this host (owner-declared; ships empty) (`paidgate.py:150`).
pub const METERED_KEY: &str = "seat.metered_families";
/// The metered families the owner admits (owner-declared; ships empty) (`paidgate.py:152`).
pub const ALLOWED_KEY: &str = "seat.paid_families_allowed";
/// The native harness word a claude-native seat spends its native family through (`paidgate.py:166`,
/// `tokensource.NATIVE_HARNESS`).
pub const NATIVE_HARNESS: &str = "claude-native";

/// The family a record spends, or None: its own `family`, else `native` for a claude-native seat
/// (`paidgate.py:161-167`).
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

/// The family a seat's start spends: its record's `family`, else the native family of a claude-native
/// seat (`paidgate.py:170-175`).
pub fn paid_family_of(
    settings: &dyn Settings,
    record: &serde_json::Map<String, serde_json::Value>,
) -> Result<Option<String>, Error> {
    let native = match settings.setting("seats.native_family") {
        Lookup::Value(v) => v.as_str().map(str::to_owned),
        Lookup::Absent => None,
        // gen3 `paidgate.family_of` reads this with `home.setting(...)` and NEVER catches
        // (`paidgate.py:63`): an unreadable home raised there and the start was refused before the gate
        // could run. Folding it to `None` would make a record that names no `family` skip the money gate
        // entirely and start unmetered — a fail-open on the owner's spend. So an unreadable read is
        // [`Error::Unreadable`], and `paid_refusal` refuses rather than admitting a family it never judged.
        Lookup::Unreadable(why) => return Err(Error::unreadable(why)),
    };
    Ok(named_family(record, native.as_deref()))
}

/// The census's family-word grammar (`paidgate.py:154`, `tokensource._WORD`): `\A[a-z][a-z0-9_-]{0,31}\Z`.
pub(crate) fn is_family_word(word: &str) -> bool {
    let bytes = word.as_bytes();
    let len_ok = (1..=32).contains(&bytes.len());
    len_ok
        && bytes[0].is_ascii_lowercase()
        && bytes[1..]
            .iter()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || *b == b'_' || *b == b'-')
}

/// Why this start is refused — a metered family the owner has not allowed — else None
/// (`paidgate.py:177-194`).
///
/// THE CONSUMER POLICY (the ruling). gen3's `_words` folds an unreadable home into `()`. Here the two
/// lists are read through [`words_from`], so an unreadable `seat.metered_families` or
/// `seat.paid_families_allowed` is [`Error::Unreadable`] rather than a silent empty — the gate cannot
/// know what is metered or allowed, so it says so instead of admitting a family it never checked.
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

/// The words that clear a driver's `until` rather than naming an instant (`driver.py:22`).
pub const NEVER: &[&str] = &["none", "never", "-"];
/// The verb-recorded antigravity launch witness (`driver.py:23`).
pub const AGY_LAUNCH: &str = "antigravity_launch";

/// The record's `driver_state` while a coordinator can still drive the seat, else None
/// (`driver.py:26-44`).
///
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

/// `\A[A-Za-z0-9][A-Za-z0-9._:/@+-]{0,99}(\[1m\])?\Z` (`patterns.py:7`, `MODEL`).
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

/// One explicit model in launch words (`patterns.py:14-30` `launch_model`).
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

/// The effective agy selector carried by a Start, never an env label or a model written on a seat
/// (`driver.py:47-64`).
pub fn antigravity_model(command: &str, shell: bool) -> Option<String> {
    let words: Vec<String> = if shell {
        if command.contains('\n') || command.contains('\r') { return None; }
        // `shlex.shlex(posix=True, punctuation_chars=True)`: `();<>|&` are words of their own.
        let mut split = match split_punctuation(command) {
            Ok(words) => words,
            Err(_) => return None,
        };
        if split.first().map(String::as_str) == Some("cd") && split.get(2).map(String::as_str) == Some("&&") {
            split.drain(0..3);
        }
        if split.first().map(String::as_str) == Some("exec") { split.remove(0); }
        if split
            .iter()
            .any(|w| !w.is_empty() && w.chars().all(|c| "();<>|&".contains(c)))
        {
            return None;
        }
        split
    } else {
        match split_words(command) {
            Ok(words) => words,
            Err(_) => return None,
        }
    };
    let mut i = 0;
    while i < words.len() && (words[i] == "env" || is_env_assign(&words[i])) {
        i += 1;
    }
    let tail = &words[i..];
    match tail.first() {
        Some(first) if basename(first) == "agy" => launch_model(tail),
        _ => None,
    }
}

/// Split a shell line treating `();<>|&` as single-character words (Python `shlex` with
/// `punctuation_chars=True`), on top of posix whitespace splitting.
fn split_punctuation(command: &str) -> Result<Vec<String>, String> {
    // Split off punctuation runs into their own tokens, then hand the rest to `split_words`. A quote
    // spans punctuation, so this walks chars tracking quote state.
    let chars: Vec<char> = command.chars().collect();
    let mut out: Vec<String> = Vec::new();
    let mut buf = String::new();
    let mut i = 0;
    let flush = |buf: &mut String, out: &mut Vec<String>| {
        if !buf.is_empty() { out.push(std::mem::take(buf)); }
    };
    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' {
            let quote_c = c;
            let mut j = i + 1;
            buf.push(quote_c);
            while j < chars.len() {
                let d = chars[j];
                buf.push(d);
                if d == '\\' && quote_c == '"' && j + 1 < chars.len() {
                    buf.push(chars[j + 1]);
                    j += 2;
                    continue;
                }
                if d == quote_c { break; }
                j += 1;
            }
            if j >= chars.len() { return Err("No closing quotation".to_owned()); }
            i = j + 1;
            continue;
        }
        if "();<>|&".contains(c) {
            // Python shlex groups a run of punctuation chars into ONE token (`&&`, `||`, `;;`).
            flush(&mut buf, &mut out);
            let mut run = String::new();
            while i < chars.len() && "();<>|&".contains(chars[i]) {
                run.push(chars[i]);
                i += 1;
            }
            out.push(run);
            continue;
        }
        if c.is_whitespace() {
            flush(&mut buf, &mut out);
            i += 1;
            continue;
        }
        mount_char(&mut buf, &chars, &mut i);
    }
    flush(&mut buf, &mut out);
    // The tokens above still carry shell quoting; unquote each through `split_words`.
    let mut words = Vec::new();
    for tok in out {
        if !tok.is_empty() && tok.chars().all(|c| "();<>|&".contains(c)) {
            words.push(tok);
            continue;
        }
        words.append(&mut split_words(&tok)?);
    }
    Ok(words)
}

/// Append the next ordinary char (with backslash escaping) and advance `i`.
fn mount_char(buf: &mut String, chars: &[char], i: &mut usize) {
    let c = chars[*i];
    if c == '\\' && *i + 1 < chars.len() {
        buf.push(chars[*i + 1]);
        *i += 2;
    } else {
        buf.push(c);
        *i += 1;
    }
}

/// `(epoch, why)` for a record's `until` (`driver.py:98-118`).
///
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

/// Why a driven seat's coordinator would stop on its first pass, or None (`driver.py:121-134`).
pub fn past_until(
    record: &serde_json::Map<String, serde_json::Value>,
    now: f64,
) -> Option<String> {
    let until = record.get("until")?;
    match until {
        serde_json::Value::Null => return None,
        serde_json::Value::String(s) if s.is_empty() => return None,
        _ => {}
    }
    let (epoch, why) = until_epoch(until);
    if let Some(why) = why { return Some(why); }
    let epoch = epoch?;
    if epoch <= now {
        Some(format!(
            "its driver stops on its first pass: the record's `until` is {}, which is already past",
            epoch_ts(epoch)
        ))
    } else { None }
}

/// Why a driven seat's `repo` names no clone on this host, or None (`driver.py:137-146`). A seat on
/// another node is not judged here.
pub fn missing_repo(
    record: &serde_json::Map<String, serde_json::Value>,
    node: Option<&str>,
    fs: &dyn Fs,
) -> Option<String> {
    let repo = record.get("repo").and_then(|v| v.as_str())?;
    if repo.is_empty() { return None; }
    if let Some(node) = node {
        if node != "hub" && node != "local" { return None; }
    }
    if !fs.is_dir(repo) {
        return Some(format!("its record's `repo` {repo} is not a directory on this host"));
    }
    None
}

/// The model a driven seat's `agent_cmd` actually runs: its single `--model <value>` token, else None
/// (`driver.py:149-161`).
pub fn command_model(record: &serde_json::Map<String, serde_json::Value>) -> Option<String> {
    let command = record.get("agent_cmd")?.as_str()?;
    let words = split_words(command).ok()?;
    let at: Vec<usize> = words
        .iter()
        .enumerate()
        .filter(|(_, w)| w.as_str() == "--model")
        .map(|(i, _)| i)
        .collect();
    if at.len() != 1 || at[0] + 1 >= words.len() { return None; }
    Some(words[at[0] + 1].clone())
}

/// `[(word, start, end)]` for a shell line, with each word's byte span in the ORIGINAL text, or an error
/// naming why (`driver.py:164-186`).
///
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

/// `command` with the bytes `[start, end)` replaced by `value`, quoted only when it needs quoting
/// (`driver.py:197-199`).
fn splice(command: &str, start: usize, end: usize, value: &str) -> String {
    format!("{}{}{}", &command[..start], quote(value), &command[end..])
}

/// `(fields, why)`: the record fields a driven seat's command must carry to run `model`, or why it
/// cannot (`driver.py:221-242`).
///
/// `agent_cmd` is shell text, so its model is rewritten at the TOKEN level, never by substring: a
/// `--model` inside a quoted prompt is data, not a selection, and only the one word after the flag
/// moves. `require_cmd` is the login check and its pattern names the model literally, so the command's
/// old selector is replaced there too.
/// Catalog CLIs whose model is a file the start writes, not a flag (`driver.py` `MODEL_FILE_CLIS`, 5c75bb70ff6b).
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
///
/// THE CLASS (12-10, fleet-rebuild-neon): `fleet seat model fleet-rebuild-neon claude-opus-5-5-high` wrote the record's
/// `model` while its `agent_cmd` still spelled `--model gemini-4-neon-medium`, so `fleet seat relaunch --dry-run` planned
/// `agy --model gemini-4-neon-medium` beside `FLEET_MODEL_ID=claude-opus-5-5-high`: the label said one model and the line
/// ran another. A line that names one model is aimed at the record's ([`with_model`]); a line that names none (a catalog
/// seat whose line the start fills from the record, a model-file CLI) needs no aiming; a line whose model this tree cannot
/// aim (two `--model` words, unsplittable text) is Err, so the caller refuses naming the disagreement rather than starting
/// on a model nobody recorded.
pub fn aim_at_model(
    record: &serde_json::Map<String, serde_json::Value>,
    model: &str,
) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let only_model = || serde_json::Map::from_iter([("model".into(), serde_json::Value::String(model.to_owned()))]);
    let command = record.get("agent_cmd").and_then(|v| v.as_str()).filter(|c| !c.trim().is_empty());
    let model_file = record.get("cli").and_then(|v| v.as_str()).is_some_and(|cli| MODEL_FILE_CLIS.contains(&cli));
    if command.is_none() && !model_file { return Ok(only_model()); }
    // THE LINE KEEPS ITS OWN SPELLING (census 12-10: devin seats record `devin/swe-2-1-medium` and run `--model
    // swe-2-1-medium`): a record id is the line's model under a provider prefix, so a line naming the record's last
    // segment already runs it and is left as written, and a line that spells no prefix is aimed at the last segment.
    let bare = model.rsplit('/').next().unwrap_or(model);
    let spelled = match command.and_then(|c| launch_model(&split_words(c).ok()?)) {
        Some(old) if old == model || old == bare => return Ok(only_model()),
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

/// `(fields, why)`: the record fields a driven seat's command must carry to work in `cwd`, or why it
/// cannot (`driver.py:202-218`).
///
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
