//! Declarative `SettingSpec` definitions for `fleetd-planner` keys.

use super::{Product, ReadCadence, SettingSpec, SpecKind, SpecScope};

pub const AGENTCOST_CHECKPOINT_EVERY_S: SettingSpec = SettingSpec {
    key: "agentcost.checkpoint_every_s",
    product: Product::Fleet,
    kind: SpecKind::number(600.0, 1.0, 86_400.0),
    cadence: ReadCadence::Live,
    doc: "Seconds between transcript-fold checkpoint writes in the agent-cost pass.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_ACCOUNTS: SettingSpec = SettingSpec {
    key: "autoswitch.agy_accounts",
    product: Product::Fleet,
    kind: SpecKind::Words {
        default: &[
            "acct1=",
            "acct2=HOME=~/.fleet/agy-homes/acct2 XDG_CONFIG_HOME=~/.fleet/agy-homes/acct2/.config AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1",
        ],
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "Named Antigravity account definitions (`id=ENV...`) available to the agy meter and autoswitch.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_BINARY: SettingSpec = SettingSpec {
    key: "autoswitch.agy_binary",
    product: Product::Fleet,
    kind: SpecKind::text("agy"),
    cadence: ReadCadence::Live,
    doc: "Antigravity CLI executable name resolved on PATH by the agy usage meter.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_DATA_DIR: SettingSpec = SettingSpec {
    key: "autoswitch.agy_data_dir",
    product: Product::Fleet,
    kind: SpecKind::text(".gemini/antigravity-cli"),
    cadence: ReadCadence::Live,
    doc: "Relative data directory inside each Antigravity account home.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_ENABLED: SettingSpec = SettingSpec {
    key: "autoswitch.agy_enabled",
    product: Product::Fleet,
    kind: SpecKind::bool(true),
    cadence: ReadCadence::Live,
    doc: "Whether the Antigravity usage meter and account switcher are enabled.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_HOME_OWN: SettingSpec = SettingSpec {
    key: "autoswitch.agy_home_own",
    product: Product::Fleet,
    kind: SpecKind::Words {
        default: &[".gemini", ".config/antigravity"],
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "Per-account subdirectories kept separate inside each Antigravity account home.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_RESUME_PROMPT: SettingSpec = SettingSpec {
    key: "autoswitch.agy_resume_prompt",
    product: Product::Fleet,
    kind: SpecKind::text("You were cut off by the agy account wall at {at}: account {from} is spent for the week, so you now run on account {account}, resumed on this same conversation. Re-read your last turn and your in-flight lanes, re-arm your beacon, and re-check every builder or subagent that was mid-run: they died with your old process, so relaunch any whose work did not finish. Then continue."),
    cadence: ReadCadence::Live,
    doc: "Prompt sent to resume a managed Antigravity seat after an account switch.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_SETTLE_S: SettingSpec = SettingSpec {
    key: "autoswitch.agy_settle_s",
    product: Product::Fleet,
    kind: SpecKind::number(900.0, 0.0, 86_400.0),
    cadence: ReadCadence::Live,
    doc: "Seconds an Antigravity account switch settles before another move is attempted.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_SHARED: SettingSpec = SettingSpec {
    key: "autoswitch.agy_shared",
    product: Product::Fleet,
    kind: SpecKind::Words {
        default: &[
            "conversations",
            "brain",
            "implicit",
            "annotations",
            "knowledge",
            "conversation_summaries.db",
            "history.jsonl",
            "scratch",
            "worktrees",
            "settings.json",
        ],
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "Antigravity data directory entries shared by symlink across switched account homes.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_START_S: SettingSpec = SettingSpec {
    key: "autoswitch.agy_start_s",
    product: Product::Fleet,
    kind: SpecKind::number(120.0, 1.0, 3600.0),
    cadence: ReadCadence::Live,
    doc: "Seconds allowed for a switched Antigravity seat relaunch to start.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_USAGE_FIRST_S: SettingSpec = SettingSpec {
    key: "autoswitch.agy_usage_first_s",
    product: Product::Fleet,
    kind: SpecKind::number(60.0, 1.0, 86_400.0),
    cadence: ReadCadence::AtStart,
    doc: "Seconds after startup before the first Antigravity usage meter pass runs.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_USAGE_HISTORY_S: SettingSpec = SettingSpec {
    key: "autoswitch.agy_usage_history_s",
    product: Product::Fleet,
    kind: SpecKind::number(86_400.0, 60.0, 31_536_000.0),
    cadence: ReadCadence::Live,
    doc: "Seconds of Antigravity usage samples retained per account for pace calculations.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_USAGE_RECORD: SettingSpec = SettingSpec {
    key: "autoswitch.agy_usage_record",
    product: Product::Fleet,
    kind: SpecKind::text("agy-usage.json"),
    cadence: ReadCadence::Live,
    doc: "Filename under the state directory where the Antigravity usage meter writes its snapshot.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_USAGE_TIMEOUT_S: SettingSpec = SettingSpec {
    key: "autoswitch.agy_usage_timeout_s",
    product: Product::Fleet,
    kind: SpecKind::number(60.0, 1.0, 600.0),
    cadence: ReadCadence::Live,
    doc: "Timeout in seconds for one Antigravity usage CLI probe.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_WALL_QUIET_S: SettingSpec = SettingSpec {
    key: "autoswitch.agy_wall_quiet_s",
    product: Product::Fleet,
    kind: SpecKind::number(120.0, 0.0, 86_400.0),
    cadence: ReadCadence::Live,
    doc: "Seconds an Antigravity seat stays quiet after a wall before automatic switching triggers.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_WEEKLY_BUCKET: SettingSpec = SettingSpec {
    key: "autoswitch.agy_weekly_bucket",
    product: Product::Fleet,
    kind: SpecKind::text("gemini-weekly"),
    cadence: ReadCadence::Live,
    doc: "Primary weekly quota bucket name read from Antigravity usage output.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_AGY_WEEKLY_FLOOR: SettingSpec = SettingSpec {
    key: "autoswitch.agy_weekly_floor",
    product: Product::Fleet,
    kind: SpecKind::number(0.0, 0.0, 100.0),
    cadence: ReadCadence::Live,
    doc: "Remaining weekly quota floor at or below which an Antigravity account counts as spent.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_CLAUDE_JSON_MAX_BYTES: SettingSpec = SettingSpec {
    key: "autoswitch.claude_json_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(16_777_216, 1024, 268_435_456),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from a Claude home config or credentials JSON file during autoswitch.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_DIALOG_AUTO_SEND: SettingSpec = SettingSpec {
    key: "autoswitch.dialog_auto_send",
    product: Product::Fleet,
    kind: SpecKind::bool(true),
    cadence: ReadCadence::Live,
    doc: "Whether autoswitch automatically answers post-switch limit dialogs in seat panes.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_DIALOG_LAST_ROWS: SettingSpec = SettingSpec {
    key: "autoswitch.dialog_last_rows",
    product: Product::Fleet,
    kind: SpecKind::int(6, 1, 200),
    cadence: ReadCadence::Live,
    doc: "Number of trailing terminal rows inspected when detecting a Claude Code limit dialog.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_DIALOG_SETTLE_S: SettingSpec = SettingSpec {
    key: "autoswitch.dialog_settle_s",
    product: Product::Fleet,
    kind: SpecKind::number(1.0, 0.0, 60.0),
    cadence: ReadCadence::Live,
    doc: "Seconds to wait between keystrokes when answering a Claude Code limit dialog.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_OWNER_HOME: SettingSpec = SettingSpec {
    key: "autoswitch.owner_home",
    product: Product::Fleet,
    kind: SpecKind::text("~/.claude"),
    cadence: ReadCadence::Live,
    doc: "Owner personal Claude home directory excluded from fleet account routing.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_REFUSAL_TAIL_BYTES: SettingSpec = SettingSpec {
    key: "autoswitch.refusal_tail_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(1_048_576, 1024, 134_217_728),
    cadence: ReadCadence::Live,
    doc: "Maximum trailing bytes read from a transcript when scanning for usage-limit refusals.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_RESUME_TAIL_BYTES: SettingSpec = SettingSpec {
    key: "autoswitch.resume_tail_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(8_388_608, 1024, 268_435_456),
    cadence: ReadCadence::Live,
    doc: "Maximum trailing bytes read from a transcript when checking whether helpers resumed.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_STATE_MAX_BYTES: SettingSpec = SettingSpec {
    key: "autoswitch.state_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(16_777_216, 1024, 268_435_456),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from the autoswitch state file.",
    was: &[],
    scope: SpecScope::Host,
};

pub const AUTOSWITCH_TOKEN_MARGIN_S: SettingSpec = SettingSpec {
    key: "autoswitch.token_margin_s",
    product: Product::Fleet,
    kind: SpecKind::number(60.0, 0.0, 86_400.0),
    cadence: ReadCadence::Live,
    doc: "Safety margin in seconds before an OAuth access token expiry counts as lapsed.",
    was: &[],
    scope: SpecScope::Host,
};

pub const BURN_CERTIFY_LOCK_WAIT_S: SettingSpec = SettingSpec {
    key: "burn.certify_lock_wait_s",
    product: Product::Fleet,
    kind: SpecKind::number(5.0, 0.001, 3600.0),
    cadence: ReadCadence::Live,
    doc: "Seconds that burn certification waits to acquire its store lock before failing.",
    was: &[],
    scope: SpecScope::Host,
};

pub const BURN_RECORD_MAX_BYTES: SettingSpec = SettingSpec {
    key: "burn.record_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(16_777_216, 1024, 268_435_456),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from a burn snapshot or certification record.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CAPACITY_EXPIRY_NOTICE_STATE_FILE: SettingSpec = SettingSpec {
    key: "capacity.expiry_notice_state_file",
    product: Product::Fleet,
    kind: SpecKind::text(".state/cap-expiry-notice.json"),
    cadence: ReadCadence::Live,
    doc: "State file path beneath the state root recording already-sent cap-word expiry notices.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CAPACITY_EXPIRY_NOTICE_STATE_MAX_BYTES: SettingSpec = SettingSpec {
    key: "capacity.expiry_notice_state_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(1_048_576, 1024, 67_108_864),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from the cap-word expiry notice state file.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CAPACITY_OWING_RETELL_S: SettingSpec = SettingSpec {
    key: "capacity.owing_retell_s",
    product: Product::Fleet,
    kind: SpecKind::number(0.0, 0.0, 604_800.0),
    cadence: ReadCadence::Live,
    doc: "Seconds before an unchanged owed task is repeated to its seat; 0 tells each pair once.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CAPACITY_WIDTH_HOLD_STANDDOWN: SettingSpec = SettingSpec {
    key: "capacity.width_hold_standdown",
    product: Product::Fleet,
    kind: SpecKind::bool(true),
    cadence: ReadCadence::Live,
    doc: "Whether tasks with an active stand-down are excluded from lane-deficit and idle-credit counts.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CAPACITY_WIDTH_HOLD_STATES: SettingSpec = SettingSpec {
    key: "capacity.width_hold_states",
    product: Product::Fleet,
    kind: SpecKind::Words {
        default: &["held"],
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "Placement states treated as held when computing ready and owed work for a seat.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CAPACITY_WIDTH_UMBRELLA_LINKS: SettingSpec = SettingSpec {
    key: "capacity.width_umbrella_links",
    product: Product::Fleet,
    kind: SpecKind::Words {
        default: &["parent", "continues"],
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "Task link fields that mark a referenced task as an umbrella whose children carry the work.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CLOCK_ZONEINFO_DIR: SettingSpec = SettingSpec {
    key: "clock.zoneinfo_dir",
    product: Product::Fleet,
    kind: SpecKind::text("/usr/share/zoneinfo"),
    cadence: ReadCadence::Live,
    doc: "Directory containing TZif timezone files used to resolve owner and vendor reset clocks.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CODEMODE_CURSOR_IDLE_S: SettingSpec = SettingSpec {
    key: "codemode.cursor_idle_s",
    product: Product::Fleet,
    kind: SpecKind::number(86_400.0, 60.0, 31_536_000.0),
    cadence: ReadCadence::Live,
    doc: "Seconds an unread transcript cursor is retained by the code-mode query cache.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CODEMODE_HEAD_BYTES: SettingSpec = SettingSpec {
    key: "codemode.head_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(4096, 64, 1_048_576),
    cadence: ReadCadence::Live,
    doc: "Leading bytes hashed beside file identity so truncated and regrown transcripts rescan cold.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CODEMODE_HOURS: SettingSpec = SettingSpec {
    key: "codemode.hours",
    product: Product::Fleet,
    kind: SpecKind::number(24.0, 0.1, 8760.0),
    cadence: ReadCadence::Live,
    doc: "Default window in hours reported by the code-mode query.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CODEMODE_LOOKBACK_HOURS: SettingSpec = SettingSpec {
    key: "codemode.lookback_hours",
    product: Product::Fleet,
    kind: SpecKind::number(48.0, 0.1, 8760.0),
    cadence: ReadCadence::Live,
    doc: "Default lookback horizon in hours scanned for code-mode split attribution.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CODEMODE_READ_CHUNK_BYTES: SettingSpec = SettingSpec {
    key: "codemode.read_chunk_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(8_388_608, 4096, 134_217_728),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read per chunk when scanning transcripts for code-mode telemetry.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CODEMODE_SEEK_GRAIN_BYTES: SettingSpec = SettingSpec {
    key: "codemode.seek_grain_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(1_048_576, 4096, 67_108_864),
    cadence: ReadCadence::Live,
    doc: "Bisection grain in bytes used when seeking by timestamp in large transcripts.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CODEMODE_SEEK_PROBE_LINES: SettingSpec = SettingSpec {
    key: "codemode.seek_probe_lines",
    product: Product::Fleet,
    kind: SpecKind::int(64, 1, 4096),
    cadence: ReadCadence::Live,
    doc: "Maximum lines scanned at each probe point while bisecting a transcript by timestamp.",
    was: &[],
    scope: SpecScope::Host,
};

pub const CODEMODE_SLACK_S: SettingSpec = SettingSpec {
    key: "codemode.slack_s",
    product: Product::Fleet,
    kind: SpecKind::number(3600.0, 0.0, 86_400.0),
    cadence: ReadCadence::Live,
    doc: "Leading slack in seconds read before the code-mode window to anchor prior mode state.",
    was: &[],
    scope: SpecScope::Host,
};

pub const KEYSPEND_CUTOFF_ROWS: SettingSpec = SettingSpec {
    key: "keyspend.cutoff_rows",
    product: Product::Fleet,
    kind: SpecKind::Choice {
        default: "skip",
        choices: &["skip", "count"],
    },
    cadence: ReadCadence::Live,
    doc: "Whether keyspend skips or counts proxy-usage rows dated before a pool cutoff.",
    was: &[],
    scope: SpecScope::Host,
};

pub const OFFPEAK_CLOCK_URLS: SettingSpec = SettingSpec {
    key: "offpeak.clock_urls",
    product: Product::Fleet,
    kind: SpecKind::Text {
        default: r#"{"deepseek":"https://api.deepseek.com/user/balance"}"#,
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "JSON object mapping off-peak vendor names to HTTP endpoints whose Date header proves wall clock.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_ACCOUNTS_FILE: SettingSpec = SettingSpec {
    key: "planner.accounts_file",
    product: Product::Fleet,
    kind: SpecKind::text("accounts.json"),
    cadence: ReadCadence::Live,
    doc: "Accounts inventory filename beneath the state root read by the capacity publisher.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_CATALOG_FILE: SettingSpec = SettingSpec {
    key: "planner.catalog_file",
    product: Product::Fleet,
    kind: SpecKind::text("seat-catalog.json"),
    cadence: ReadCadence::Live,
    doc: "Seat catalog filename beneath the state root read by the planner.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_FRONT_SEATS_DIR: SettingSpec = SettingSpec {
    key: "planner.front_seats_dir",
    product: Product::Fleet,
    kind: SpecKind::Text {
        default: "fleetd-front/seats",
        empty_ok: true,
    },
    cadence: ReadCadence::Live,
    doc: "Directory beneath the state root holding live seat records; empty disables reading it.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_KEYSPEND_RECORD: SettingSpec = SettingSpec {
    key: "planner.keyspend_record",
    product: Product::Fleet,
    kind: SpecKind::text(".state/keyspend.json"),
    cadence: ReadCadence::Live,
    doc: "Keyspend snapshot path beneath the state root written and read by the planner.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_METERS_CATALOG: SettingSpec = SettingSpec {
    key: "planner.meters_catalog",
    product: Product::Fleet,
    kind: SpecKind::text(""),
    cadence: ReadCadence::Live,
    doc: "Optional path beneath the state root overriding the built-in provider meter catalog.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_METERS_CATALOG_MAX_BYTES: SettingSpec = SettingSpec {
    key: "planner.meters_catalog_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(1_048_576, 1024, 67_108_864),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from an external provider meter catalog file.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_MODES_LEDGER: SettingSpec = SettingSpec {
    key: "planner.modes_ledger",
    product: Product::Fleet,
    kind: SpecKind::text(".state/capacity-modes.jsonl"),
    cadence: ReadCadence::Live,
    doc: "Append-only burn-modes ledger path beneath the state root.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_MODES_TAIL_BYTES: SettingSpec = SettingSpec {
    key: "planner.modes_tail_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(65_536, 1024, 16_777_216),
    cadence: ReadCadence::Live,
    doc: "Trailing byte span of the burn-modes ledger within which an unreadable line yields UNKNOWN.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_MONEY_RECORD: SettingSpec = SettingSpec {
    key: "planner.money_record",
    product: Product::Fleet,
    kind: SpecKind::text(".state/money-readers.json"),
    cadence: ReadCadence::Live,
    doc: "Money-readers snapshot path beneath the state root.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_PACE_RECORD: SettingSpec = SettingSpec {
    key: "planner.pace_record",
    product: Product::Fleet,
    kind: SpecKind::text(".state/even-pace.json"),
    cadence: ReadCadence::Live,
    doc: "Published even-pace capacity record path beneath the state root.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_PACE_RECORD_MAX_BYTES: SettingSpec = SettingSpec {
    key: "planner.pace_record_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(16_777_216, 1024, 268_435_456),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from the published even-pace capacity record.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_ROSTER_MAX_BYTES: SettingSpec = SettingSpec {
    key: "planner.roster_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(16_777_216, 1024, 268_435_456),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from the chat roster file when resolving seat projects.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_SEATS_DIR: SettingSpec = SettingSpec {
    key: "planner.seats_dir",
    product: Product::Fleet,
    kind: SpecKind::text("seats"),
    cadence: ReadCadence::Live,
    doc: "Seats directory beneath the state root containing per-seat folders and fallback records.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_SETTINGS_LOCK_POLL_S: SettingSpec = SettingSpec {
    key: "planner.settings_lock_poll_s",
    product: Product::Fleet,
    kind: SpecKind::number(0.02, 0.001, 60.0),
    cadence: ReadCadence::Live,
    doc: "Polling interval in seconds while waiting for the settings file lock.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_SETTINGS_LOCK_WAIT_S: SettingSpec = SettingSpec {
    key: "planner.settings_lock_wait_s",
    product: Product::Fleet,
    kind: SpecKind::number(5.0, 0.01, 3600.0),
    cadence: ReadCadence::Live,
    doc: "Seconds to wait for the settings file lock before failing a planner write.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_SLOTS_DIR: SettingSpec = SettingSpec {
    key: "planner.slots_dir",
    product: Product::Fleet,
    kind: SpecKind::text(".state"),
    cadence: ReadCadence::Live,
    doc: "Directory beneath the state root holding per-seat free-slots memos.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_SLOTS_MEMO_MAX_BYTES: SettingSpec = SettingSpec {
    key: "planner.slots_memo_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(65_536, 1024, 16_777_216),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from a single seat free-slots memo file.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_USAGE_RECORD: SettingSpec = SettingSpec {
    key: "planner.usage_record",
    product: Product::Fleet,
    kind: SpecKind::text("~/.cache/fleet/usage-reader.json"),
    cadence: ReadCadence::Live,
    doc: "Path to the native usage reader snapshot file.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANNER_WATCH_BUFFER_BYTES: SettingSpec = SettingSpec {
    key: "planner.watch_buffer_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(65_536, 1024, 16_777_216),
    cadence: ReadCadence::AtStart,
    doc: "Read buffer size in bytes for the planner resident filesystem watcher.",
    was: &[],
    scope: SpecScope::Host,
};

pub const PLANPACE_RECORD_MAX_BYTES: SettingSpec = SettingSpec {
    key: "planpace.record_max_bytes",
    product: Product::Fleet,
    kind: SpecKind::int(1_048_576, 1024, 67_108_864),
    cadence: ReadCadence::Live,
    doc: "Maximum bytes read from plan-pace limit configs, provider cards, and target files.",
    was: &[],
    scope: SpecScope::Host,
};

pub const SEATS_FACTS_COLD_FOLD_MB_S: SettingSpec = SettingSpec {
    key: "seats.facts_cold_fold_mb_s",
    product: Product::Fleet,
    kind: SpecKind::number(8.0, 0.0, 1024.0),
    cadence: ReadCadence::Live,
    doc: "Read-rate cap in MiB/s when cold-folding proxy usage ledgers; 0 disables throttling.",
    was: &[],
    scope: SpecScope::Host,
};

pub const SEATS_NATIVE_HARNESS: SettingSpec = SettingSpec {
    key: "seats.native_harness",
    product: Product::Fleet,
    kind: SpecKind::text("claude-native"),
    cadence: ReadCadence::Live,
    doc: "Harness identifier classifying a seat as running on the native Claude client.",
    was: &[],
    scope: SpecScope::Host,
};

pub const USAGESTATED_LOCK_POLL_S: SettingSpec = SettingSpec {
    key: "usagestated.lock_poll_s",
    product: Product::Fleet,
    kind: SpecKind::number(0.005, 0.001, 60.0),
    cadence: ReadCadence::Live,
    doc: "Polling interval in seconds while waiting for the usage-stated ledger lock.",
    was: &[],
    scope: SpecScope::Host,
};

pub const USAGESTATED_LOCK_WAIT_S: SettingSpec = SettingSpec {
    key: "usagestated.lock_wait_s",
    product: Product::Fleet,
    kind: SpecKind::number(30.0, 0.0, 3600.0),
    cadence: ReadCadence::Live,
    doc: "Seconds to wait for the usage-stated ledger flock before failing a write.",
    was: &[],
    scope: SpecScope::Host,
};

pub const VENDORREAD_STATE_WALLS: SettingSpec = SettingSpec {
    key: "vendorread.state_walls",
    product: Product::Fleet,
    kind: SpecKind::bool(true),
    cadence: ReadCadence::Live,
    doc: "Whether the vendor usage reader records detected vendor walls onto the usage-stated ledger.",
    was: &[],
    scope: SpecScope::Host,
};

pub const ALL: &[&SettingSpec] = &[
    &AGENTCOST_CHECKPOINT_EVERY_S,
    &AUTOSWITCH_AGY_ACCOUNTS,
    &AUTOSWITCH_AGY_BINARY,
    &AUTOSWITCH_AGY_DATA_DIR,
    &AUTOSWITCH_AGY_ENABLED,
    &AUTOSWITCH_AGY_HOME_OWN,
    &AUTOSWITCH_AGY_RESUME_PROMPT,
    &AUTOSWITCH_AGY_SETTLE_S,
    &AUTOSWITCH_AGY_SHARED,
    &AUTOSWITCH_AGY_START_S,
    &AUTOSWITCH_AGY_USAGE_FIRST_S,
    &AUTOSWITCH_AGY_USAGE_HISTORY_S,
    &AUTOSWITCH_AGY_USAGE_RECORD,
    &AUTOSWITCH_AGY_USAGE_TIMEOUT_S,
    &AUTOSWITCH_AGY_WALL_QUIET_S,
    &AUTOSWITCH_AGY_WEEKLY_BUCKET,
    &AUTOSWITCH_AGY_WEEKLY_FLOOR,
    &AUTOSWITCH_CLAUDE_JSON_MAX_BYTES,
    &AUTOSWITCH_DIALOG_AUTO_SEND,
    &AUTOSWITCH_DIALOG_LAST_ROWS,
    &AUTOSWITCH_DIALOG_SETTLE_S,
    &AUTOSWITCH_OWNER_HOME,
    &AUTOSWITCH_REFUSAL_TAIL_BYTES,
    &AUTOSWITCH_RESUME_TAIL_BYTES,
    &AUTOSWITCH_STATE_MAX_BYTES,
    &AUTOSWITCH_TOKEN_MARGIN_S,
    &BURN_CERTIFY_LOCK_WAIT_S,
    &BURN_RECORD_MAX_BYTES,
    &CAPACITY_EXPIRY_NOTICE_STATE_FILE,
    &CAPACITY_EXPIRY_NOTICE_STATE_MAX_BYTES,
    &CAPACITY_OWING_RETELL_S,
    &CAPACITY_WIDTH_HOLD_STANDDOWN,
    &CAPACITY_WIDTH_HOLD_STATES,
    &CAPACITY_WIDTH_UMBRELLA_LINKS,
    &CLOCK_ZONEINFO_DIR,
    &CODEMODE_CURSOR_IDLE_S,
    &CODEMODE_HEAD_BYTES,
    &CODEMODE_HOURS,
    &CODEMODE_LOOKBACK_HOURS,
    &CODEMODE_READ_CHUNK_BYTES,
    &CODEMODE_SEEK_GRAIN_BYTES,
    &CODEMODE_SEEK_PROBE_LINES,
    &CODEMODE_SLACK_S,
    &KEYSPEND_CUTOFF_ROWS,
    &OFFPEAK_CLOCK_URLS,
    &PLANNER_ACCOUNTS_FILE,
    &PLANNER_CATALOG_FILE,
    &PLANNER_FRONT_SEATS_DIR,
    &PLANNER_KEYSPEND_RECORD,
    &PLANNER_METERS_CATALOG,
    &PLANNER_METERS_CATALOG_MAX_BYTES,
    &PLANNER_MODES_LEDGER,
    &PLANNER_MODES_TAIL_BYTES,
    &PLANNER_MONEY_RECORD,
    &PLANNER_PACE_RECORD,
    &PLANNER_PACE_RECORD_MAX_BYTES,
    &PLANNER_ROSTER_MAX_BYTES,
    &PLANNER_SEATS_DIR,
    &PLANNER_SETTINGS_LOCK_POLL_S,
    &PLANNER_SETTINGS_LOCK_WAIT_S,
    &PLANNER_SLOTS_DIR,
    &PLANNER_SLOTS_MEMO_MAX_BYTES,
    &PLANNER_USAGE_RECORD,
    &PLANNER_WATCH_BUFFER_BYTES,
    &PLANPACE_RECORD_MAX_BYTES,
    &SEATS_FACTS_COLD_FOLD_MB_S,
    &SEATS_NATIVE_HARNESS,
    &USAGESTATED_LOCK_POLL_S,
    &USAGESTATED_LOCK_WAIT_S,
    &VENDORREAD_STATE_WALLS,
];
