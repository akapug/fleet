//! The front's settings: every limit it runs under, each with its named default, read from the fleet's host override,
//! `<global>/settings.json` (gen3's flat fleet override file, `{key: value}`; see `Settings::load` for why that file).
//! DECISIONS.md: no hardcodes. Duty 11 owns the settings engine (catalog, overrides envelope, ledger); until it lands the
//! front reads its own keys from that one file, through each key's `--until` deadline as gen3 reads it, and a key the
//! file does not name takes the default below. Nothing in the file stops the front, as nothing in it stops gen3's: a
//! value its law refuses reads the key's default and is said at start in gen3's words (`Settings::read`). A stored key of the front's own piece that it does not
//! read is left as gen3's read leaves it (fleetd/settings_products.py `read` reads only the keys it is asked for), and
//! said once at start in gen3's `settings diff` words (`ignored`): retired, with gen3's reason, or not a settings key.
//! Refusing an unknown key is for writes (gen3 `_refusal`, settings_products.py:617-627), which are duty 11's.

use fleetd_infra::time::UtcTimestamp;
pub(crate) use fleetd_infra::text::repr as py_str;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::OnceLock;
use std::time::Duration;

/// The host override's file name in the global dir (gen3 fleetd/settings_products.py:42 `CONFIG`).
pub const SETTINGS_FILE: &str = "settings.json";

/// `values` as gen3 reads them at `now` (unix seconds): each key through its timed write (fleetd/settings_until.py
/// `view`, applied per key by fleetd/settings_products.py `_pick`). A key whose record matches its value and whose
/// deadline (positive finite Unix epoch number or RFC3339/ISO-8601 UTC string) has passed reads the value the write
/// replaced (`prior`/`prior_present`, or legacy `was`), or is absent when it replaced none; before the deadline, or
/// with no matching record, the key reads as written. Nothing is rewritten.
pub fn until_view(values: &Map<String, Value>, now: f64) -> Map<String, Value> {
    fleetd_infra::settings_until::until_view(values, now)
}

/// The protocol's frame ceiling (client/PROTOCOL.md v1.1: MaxFrameBytes). A wire constant, not a tunable: the settings
/// below may lower the bound, never raise it.
pub const MAX_WIRE_FRAME_BYTES: u64 = 16 << 20;

/// What a setting holds.
#[derive(Clone, Copy, Debug)]
pub enum Kind {
    /// A whole number within [min, max].
    Count { default: u64, min: u64, max: u64 },
    /// Seconds, a finite number within [min, max].
    Seconds { default: f64, min: f64, max: f64 },
    /// A fraction within [min, max].
    Fraction { default: f64, min: f64, max: f64 },
    /// A file name relative to the state root, confined beneath it.
    File { default: &'static str },
    /// Seconds per op: an object of op names to numbers within [min, max]; none named by default.
    SecondsByOp { min: f64, max: f64 },
    /// Milliseconds, a whole number within [min, max] (gen3's `_ms` keys).
    Millis { default: u64, min: u64, max: u64 },
}

/// The front's own piece of the catalog: gen3's `fleetd` piece owns the keys under this prefix (fleetd/pieces.json,
/// `defaults.d/fleetd.json`). A stored key here that neither the front nor the catalog holds is said at start (`ignored`).
pub const FRONT_PIECE: &str = "fleetd.";

/// Gen3's catalog, one ledger row per key of fleetd/defaults.d (class `setting`, source `fleetd/defaults.d/<part>#<key>`),
/// compiled in with the rest of the ledger.
fn catalog() -> &'static HashSet<String> {
    static KEYS: OnceLock<HashSet<String>> = OnceLock::new();
    KEYS.get_or_init(|| {
        rows("setting")
            .filter_map(|row| row.source.split_once('#').map(|(_, key)| key.to_owned()))
            .collect()
    })
}

/// Gen3's retired keys with their reasons, both products' (fleetd/defaults.json and fab-defaults.json `retired`): one
/// ledger row each, class `setting_retired`, source `<file>#retired.<key>`, the reason in `why`. A key both retired
/// reads fleet's reason, as the fleet product's `_retired_why` asks its own table first (settings_products.py:1224).
fn retired() -> &'static HashMap<String, String> {
    static KEYS: OnceLock<HashMap<String, String>> = OnceLock::new();
    KEYS.get_or_init(|| {
        let mut keys = HashMap::new();
        for row in rows("setting_retired") {
            let Some((file, key)) = row.source.split_once("#retired.") else {
                continue;
            };
            let why = row.why.unwrap_or_default();
            if file == FLEET_CATALOG {
                keys.insert(key.to_owned(), why);
            } else {
                keys.entry(key.to_owned()).or_insert(why);
            }
        }
        keys
    })
}

/// The fleet product's catalog, whose retired table the front's reason reads first.
const FLEET_CATALOG: &str = "fleetd/defaults.json";

/// One compiled ledger row, as much of it as the settings read.
#[derive(Deserialize)]
struct Row {
    class: String,
    source: String,
    #[serde(default)]
    why: Option<String>,
}

/// The compiled ledger's rows of `class`.
fn rows(class: &'static str) -> impl Iterator<Item = Row> {
    crate::words::ROWS
        .lines()
        .filter_map(|line| fleetd_infra::json::decode::<Row>(line.as_bytes()).ok())
        .filter(move |row| row.class == class)
}

/// What a start says about the stored keys of the front's piece it does not read, one line each in key order, in gen3's
/// `settings diff` words (fleetd/settings_products.py `_diff`): a retired key is `KEY: IGNORED (retired: WHY)`, any
/// other `KEY: REFUSED (KEY is not a settings key (fleet settings explain lists them)); the default stands`. Each is
/// left unread, as gen3's front leaves it.
pub fn ignored(values: &Map<String, Value>) -> Vec<String> {
    let mut keys: Vec<&String> = values
        .keys()
        .filter(|k| k.starts_with(FRONT_PIECE))
        .filter(|k| SPECS.iter().all(|s| s.key != k.as_str()) && !catalog().contains(k.as_str()))
        .collect();
    keys.sort();
    keys.into_iter()
        .map(|key| match retired().get(key.as_str()) {
            Some(why) => format!("{key}: IGNORED (retired: {why})"),
            None => format!(
                "{key}: REFUSED ({key} is not a settings key (fleet settings explain lists them)); the default stands"
            ),
        })
        .collect()
}

/// One setting: its key, kind and why it exists.
pub struct Spec {
    pub key: &'static str,
    pub kind: Kind,
    pub doc: &'static str,
}

/// Every setting the front reads. Gen3's key, default and bounds are kept where gen3 has the key (fleetd/defaults.d/fleetd.json).
pub const SPECS: &[Spec] = &[
    Spec {
        key: "fleetd.max_connections",
        kind: Kind::Count { default: 64, min: 1, max: 65535 },
        doc: "Calls the front holds at once. Past it a dial is closed unanswered (a hook caller reads that as unread).",
    },
    Spec {
        key: "fleetd.max_frame_bytes",
        kind: Kind::Count { default: MAX_WIRE_FRAME_BYTES, min: 512, max: MAX_WIRE_FRAME_BYTES },
        doc: "The largest request body; refused on the 4-byte length prefix before the body is read.",
    },
    Spec {
        key: "fleetd.max_response_bytes",
        kind: Kind::Count { default: MAX_WIRE_FRAME_BYTES, min: 512, max: MAX_WIRE_FRAME_BYTES },
        doc: "The largest answer; a bigger one is refused response_too_large, naming its size.",
    },
    Spec {
        key: "fleetd.hello_timeout_s",
        kind: Kind::Seconds { default: 2.0, min: 0.001, max: 600.0 },
        doc: "How long a connection may take to send its hello. A silent dial holds a slot no longer than this.",
    },
    Spec {
        key: "fleetd.request_timeout_s",
        kind: Kind::Seconds { default: 5.0, min: 0.1, max: 600.0 },
        doc: "How long a connection may take to send its one request after the ack.",
    },
    Spec {
        key: "fleetd.write_timeout_s",
        kind: Kind::Seconds { default: 2.0, min: 0.001, max: 600.0 },
        doc: "How long an answer may take to leave; a caller that stops reading is dropped past it.",
    },
    Spec {
        key: "fleetd.conn_stack_bytes",
        kind: Kind::Count { default: 2 << 20, min: 64 << 10, max: 64 << 20 },
        doc: "The stack of each connection's thread (one thread per admitted call, docs/duty1-front.md Concurrency).",
    },
    Spec {
        key: "fleetd.stop_budget_s",
        kind: Kind::Seconds { default: 5.0, min: 0.0, max: 85.0 },
        doc: "The whole stop's budget.",
    },
    Spec {
        key: "fleetd.stop_drain_fraction",
        kind: Kind::Fraction { default: 0.2, min: 0.0, max: 0.9 },
        doc: "The share of the stop budget admitted calls get to finish before they are cut.",
    },
    Spec {
        key: "fleetd.stop_poll_s",
        kind: Kind::Seconds { default: 0.02, min: 0.001, max: 60.0 },
        doc: "The stride between checks of admitted calls during the stop drain, capped by what is left of the drain. Reproduces the tip's drain/50 for the default stop (5.0 s x 0.2 = 1.0 s -> 20 ms); a setting so the interval is a named default, never a bare literal.",
    },
    Spec {
        key: "fleetd.watchdog_s",
        kind: Kind::Seconds { default: 120.0, min: 0.0, max: 3600.0 },
        doc: "The front's systemd watchdog timeout: the front arms it from its accept loop's first turn (sd_notify WATCHDOG_USEC=) and sends WATCHDOG=1 from its turns while calls are answered (none while its call pool is saturated with no call finishing since the last keepalive; a parked wait's end does not count), so a front that stops serving is restarted by systemd (Restart=on-failure). Reloads disarm the watchdog until the next front's loop arms it. 0 sends WATCHDOG_USEC=0 to disable.",
    },
    Spec {
        key: "fleetd.handover_arm_s",
        kind: Kind::Seconds { default: 120.0, min: 1.0, max: 3600.0 },
        doc: "On a reload (SIGHUP, the unit's ExecReload), how long the serving front waits for the next front started beside it to build and arm at its accept gate. Past this, the next front is stopped and the serving front continues.",
    },
    Spec {
        key: "fleetd.handover_adopt_s",
        kind: Kind::Seconds { default: 10.0, min: 0.1, max: 120.0 },
        doc: "On a reload under a service manager, how long the serving front waits for the manager to adopt the next front as the unit's main process (MAINPID=, verified through systemctl show) before reclaiming ownership and serving on.",
    },
    Spec {
        key: "fleetd.max_waits",
        kind: Kind::Count { default: 64, min: 1, max: 65536 },
        doc: "Long polls (chat.wait, chat.rapid_wait, replica.since) parked at once. A parked wait leaves the call pool, so waiters never starve other calls; one past this is refused too_many_waits.",
    },
    Spec {
        key: "fleetd.handler_timeout_s",
        kind: Kind::Seconds { default: 30.0, min: 0.001, max: 3600.0 },
        doc: "How long a handler's body may run before its caller is answered handler_deadline. The body runs on to its end; its answer is kept for a retry carrying the same attempt.",
    },
    Spec {
        key: "fleetd.release_export_check_timeout_s",
        kind: Kind::Seconds { default: 55.0, min: 0.001, max: 55.0 },
        doc: "Deadline for release export --check only. A 30s train check needs headroom, but a stuck check must answer handler_deadline before the kept client's 60s read limit. An explicit cli.run handler deadline takes precedence.",
    },
    Spec {
        key: "fleetd.handler_deadlines_s",
        kind: Kind::SecondsByOp { min: 0.001, max: 3600.0 },
        doc: "A handler's own deadline, by op ({\"work.claim\": 100}), over the route table's deadline_s and fleetd.handler_timeout_s. An op the table does not hold refuses the start.",
    },
    Spec {
        key: "fleetd.attempt_memo",
        kind: Kind::Count { default: 256, min: 1, max: 65536 },
        doc: "Finished writes whose answer a late try with the same attempt reads instead of running the write again.",
    },
    Spec {
        key: "fleetd.attempt_memo_timeout_s",
        kind: Kind::Seconds { default: 120.0, min: 0.001, max: 3600.0 },
        doc: "How long a finished write's answer is kept for a late try.",
    },
    Spec {
        key: "front.attempt_age_max_s",
        kind: Kind::Seconds { default: 1800.0, min: 1.0, max: 86_400.0 },
        doc: "Seconds an in-flight front write attempt may stay running before the hub running-attempts row and front health check alarm broken.",
    },
    Spec {
        key: "fleetd.page_bytes",
        kind: Kind::Count { default: 1 << 20, min: 64 << 10, max: MAX_WIRE_FRAME_BYTES },
        doc: "The encoded bytes of one page of a list answer too big for one frame: defaults to 1 MiB so full list answers stream in <=1 MiB pages, clamped inside the response bound.",
    },
    Spec {
        key: "fleetd.page_hold_s",
        kind: Kind::Seconds { default: 30.0, min: 1.0, max: 3600.0 },
        doc: "How long a paged answer's next page waits for its cursor; one nobody followed in this long answers page_expired.",
    },
    Spec {
        key: "fleetd.page_held_bytes",
        kind: Kind::Count { default: 512 << 20, min: 16 << 20, max: 8 << 30 },
        doc: "The answer text held for page cursors, every caller's together: a new paged answer drops the oldest held one to fit, and one answer past this is refused response_too_large.",
    },
    Spec {
        key: "fleetd.ready_warm_wait_ms",
        kind: Kind::Millis { default: 240_000, min: 0, max: 3_600_000 },
        doc: "How long after it says ready the front keeps asking its duties whether their warm state is loaded, to mark its phase record warm. Past it the front stops asking and names the duties still warming.",
    },
    Spec {
        key: "fleetd.warm_poll_s",
        kind: Kind::Seconds { default: 0.25, min: 0.001, max: 60.0 },
        doc: "The stride between two checks of the duties' warm state after ready.",
    },
    Spec {
        key: "fleetd.identities_file",
        kind: Kind::File { default: "identities.json" },
        doc: "Standing identities seed file ({generation, keys}): each time it changes, rows not yet in the front's identity store are imported. The store proves callers.",
    },
    Spec {
        key: "fleetd.domain_file",
        kind: Kind::File { default: "domain.json" },
        doc: "The domain record: the domain id a proof signs and the start epoch.",
    },
    Spec {
        key: "fleetd.malloc_trim_s",
        kind: Kind::Seconds { default: 60.0, min: 0.0, max: 86400.0 },
        doc: "Seconds between two trims of the front's heap (glibc malloc_trim(0)): once the arenas hold enough free bytes, free pages return to the kernel and ops.stats memory.trim reports RssAnon before and after. Re-read live before each trim; 0 disables.",
    },
    Spec {
        key: "fleetd.ledger_line_max_bytes",
        kind: Kind::Count { default: fleetd_infra::lines::LINE_MAX_BYTES as u64, min: 4 << 10, max: 1 << 30 },
        doc: "The longest line the front's ledger readers hold: each streaming reader reads a line at a time through a 64 KiB window rather than buffering whole files; a longer line is consumed without buffering and treated as torn or unreadable. Read at start.",
    },
    Spec {
        key: "fleetd.chat_dir",
        kind: Kind::File { default: "chat" },
        doc: "The chat store directory beneath the state root. Live, it is the link to the rooms in shared memory.",
    },
    Spec {
        key: "fleetd.heap_census_s",
        kind: Kind::Seconds { default: 300.0, min: 0.0, max: 86400.0 },
        doc: "Seconds between two heap census lines: every long-lived structure of the front and its duties with its entries, heap bytes and bound, beside glibc's mallinfo2, RssAnon and thread count, appended to fleetd.heap_census_file. Re-read live when host overrides change; 0 disables census writes while ops.stats still answers.",
    },
    Spec {
        key: "fleetd.heap_census_file",
        kind: Kind::File { default: "heap-census.gen5.jsonl" },
        doc: "The heap census's JSON-lines file beneath the state root (fleetd.heap_census_s).",
    },
    Spec {
        key: "fleetd.heap_census_max_bytes",
        kind: Kind::Count { default: 64 << 20, min: 64 << 10, max: 4 << 30 },
        doc: "The heap census file's size past which it is renamed to <file>.1 (the one older generation kept) before the next line, so the census never grows with the front's age.",
    },
    Spec {
        key: "fleetd.heap_census_budget_ms",
        kind: Kind::Count { default: 200, min: 1, max: 60_000 },
        doc: "The most a heap census pass spends reading structures: past it the pass takes no more locks and marks remaining structures 'skipped: over budget'. A pass never waits on a lock ('skipped: busy') and samples collections past 64 entries ('estimate'). Re-read live.",
    },
    Spec {
        key: "fleetd.store_keep_land_settlements",
        kind: Kind::Count { default: 500, min: 50, max: 1_000_000 },
        doc: "Newest land settlement receipts kept by the front's store at each start.",
    },
    Spec {
        key: "fleetd.store_keep_land_admissions",
        kind: Kind::Count { default: 1000, min: 50, max: 1_000_000 },
        doc: "Newest land admission receipts kept by the front's store at each start.",
    },
];

/// The settings the front runs under, read once at start (the heap census reads its own keys again as the host override
/// changes: crate::heap::Schedule).
#[derive(Clone, Debug)]
pub struct Settings {
    pub max_connections: usize,
    pub max_frame_bytes: usize,
    pub max_response_bytes: usize,
    pub hello_timeout: Duration,
    pub request_timeout: Duration,
    pub write_timeout: Duration,
    pub conn_stack_bytes: usize,
    pub stop_budget: Duration,
    pub stop_drain_fraction: f64,
    /// The stride between checks of admitted calls during the stop drain.
    pub stop_poll: Duration,
    pub identities_file: String,
    pub domain_file: String,
    /// The chat store, relative to the state root (`fleetd.chat_dir`).
    pub chat_dir: String,
    pub max_waits: usize,
    pub handler_timeout: Duration,
    pub release_export_check_timeout: Duration,
    pub handler_deadlines: HashMap<String, Duration>,
    pub attempt_memo: usize,
    pub attempt_memo_timeout: Duration,
    /// Max age an in-flight write attempt may run before front health and the hub alarm (`front.attempt_age_max_s`).
    pub attempt_age_max: Duration,
    pub page_bytes: usize,
    pub page_hold: Duration,
    pub page_held_bytes: usize,
    /// How long a reload waits for the next front to arm at its gate.
    pub handover_arm: Duration,
    /// How long a reload waits for the manager to read the next front as the main process.
    pub handover_adopt: Duration,
    /// The systemd watchdog timeout the front arms from its accept loop; zero is off (`fleetd.watchdog_s`).
    pub watchdog: Duration,
    /// How long after ready the front asks its duties whether they are warm.
    pub ready_warm_wait: Duration,
    /// The stride between two of those asks.
    pub warm_poll: Duration,
    /// Between two trims of the heap's free pages; zero trims never (`fleetd.malloc_trim_s`).
    pub malloc_trim: Duration,
    /// Between two heap census lines; zero writes none (`fleetd.heap_census_s`).
    pub heap_census: Duration,
    /// The heap census file, relative to the state root (`fleetd.heap_census_file`).
    pub heap_census_file: String,
    /// The census file's size past which it rotates to `.1` (`fleetd.heap_census_max_bytes`).
    pub heap_census_max_bytes: u64,
    /// The most a census pass spends reading structures (`fleetd.heap_census_budget_ms`).
    pub heap_census_budget: Duration,
    /// The longest line a ledger reader holds (`fleetd.ledger_line_max_bytes`, fleetd_infra::lines).
    pub ledger_line_max_bytes: usize,
    /// Newest land settlement receipts kept by the front's store (`fleetd.store_keep_land_settlements`).
    pub store_keep_land_settlements: u64,
    /// Newest land admission receipts kept by the front's store (`fleetd.store_keep_land_admissions`).
    pub store_keep_land_admissions: u64,
}

impl Settings {
    /// The settings with no file: every default.
    pub fn defaults() -> Settings {
        let (settings, refused) = Settings::from_values(&Map::new());
        debug_assert!(
            refused.is_empty(),
            "the named defaults are within their own bounds"
        );
        settings
    }

    /// Read the fleet's host override, `<global>/settings.json` (`global`: listen::global_dir_from_env, the fleet home's
    /// `_global`, or the one root an explicit `FLEETD_STATE_ROOT` names). That is the file gen3's front reads its
    /// `fleetd.*` keys from: the live unit runs `--state-root <global>/fleetd-front --fleet-home <home>`, and a named
    /// fleet home's override is `<home>/_global/settings.json` (gen3 fleetd/compose.py:367-377 `settings_files`, read by
    /// fleetd/settings_products.py `_Product.read`); nothing under the state root is read. Each key is read through its
    /// `--until` deadline (`until_view`). Nothing in the file stops the front, as nothing in it stops gen3's: see `read`.
    pub fn load(global: &Path) -> Result<Settings, String> {
        Settings::read(global).map(|(settings, _)| settings)
    }

    /// As `load`, with what a start says about the file, one line each, naming it. Gen3's front starts whatever the file
    /// holds (gen3 oracle job_c540df1900489aba08b5f99d) and its `fleet settings diff` says why a key reads its default:
    /// - absent: every default, nothing said;
    /// - unreadable, not JSON or not an object: every default, `<file> did not read: WHY; the defaults stand` (gen3:
    ///   "fleet's host override (settings.json) did not read: WHY", "... is not a JSON object");
    /// - a key the front reads with a value its law refuses: that key's default, `<file>: KEY: REFUSED (WHY); the default
    ///   stands`, WHY in gen3's `value_error` words (`refused`);
    /// - a stored key of the front's piece it does not read: left, said as `ignored` says it.
    ///
    /// The one error is a clock that does not read, which the `--until` deadlines need.
    pub fn read(global: &Path) -> Result<(Settings, Vec<String>), String> {
        let path = global.join(SETTINGS_FILE);
        let file = path.display();
        let unread = |why: String| {
            (
                Settings::defaults(),
                vec![format!("{file} {why}; the defaults stand")],
            )
        };
        let values = match std::fs::read(&path) {
            Ok(bytes) => match fleetd_infra::json::decode::<Value>(&bytes) {
                Ok(Value::Object(map)) => map,
                Ok(_) => return Ok(unread("is not a JSON object".into())),
                Err(e) => return Ok(unread(format!("did not read: {e}"))),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(e) => return Ok(unread(format!("did not read: {e}"))),
        };
        let now = UtcTimestamp::now()
            .map(UtcTimestamp::as_unix_f64)
            .ok_or_else(|| format!("{file}: the clock does not read"))?;
        let view = until_view(&values, now);
        let (settings, refused) = Settings::from_values(&view);
        let said = refused
            .into_iter()
            .chain(ignored(&view))
            .map(|line| format!("{file}: {line}"))
            .collect();
        Ok((settings, said))
    }

    /// The settings `values` name, each key the front reads taking its default where the value is refused, and one
    /// `KEY: REFUSED (WHY); the default stands` line per refused key, in SPECS order (gen3 `_pick_doc`: "override
    /// refused", the shipped default answers).
    pub fn from_values(values: &Map<String, Value>) -> (Settings, Vec<String>) {
        let mut refused = Vec::new();
        let mut get = |key: &str| -> Value {
            let spec = SPECS
                .iter()
                .find(|s| s.key == key)
                .expect("a key the front reads has a spec");
            checked(spec, values.get(key)).unwrap_or_else(|why| {
                refused.push(format!("{key}: REFUSED ({why}); the default stands"));
                spec.default()
            })
        };
        let mut count = |key: &str| get(key).as_u64().expect("checked as a count");
        let max_connections = count("fleetd.max_connections") as usize;
        let max_frame_bytes = count("fleetd.max_frame_bytes") as usize;
        let max_response_bytes = count("fleetd.max_response_bytes") as usize;
        let conn_stack_bytes = count("fleetd.conn_stack_bytes") as usize;
        let max_waits = count("fleetd.max_waits") as usize;
        let attempt_memo = count("fleetd.attempt_memo") as usize;
        let page_bytes = count("fleetd.page_bytes") as usize;
        let page_held_bytes = count("fleetd.page_held_bytes") as usize;
        let ready_warm_wait = Duration::from_millis(count("fleetd.ready_warm_wait_ms"));
        let heap_census_max_bytes = count("fleetd.heap_census_max_bytes");
        let heap_census_budget = Duration::from_millis(count("fleetd.heap_census_budget_ms"));
        let ledger_line_max_bytes = count("fleetd.ledger_line_max_bytes") as usize;
        let store_keep_land_settlements = count("fleetd.store_keep_land_settlements");
        let store_keep_land_admissions = count("fleetd.store_keep_land_admissions");
        let mut secs =
            |key: &str| fleetd_infra::time::safe_duration_secs(get(key).as_f64().expect("checked as seconds"));
        let hello_timeout = secs("fleetd.hello_timeout_s");
        let request_timeout = secs("fleetd.request_timeout_s");
        let write_timeout = secs("fleetd.write_timeout_s");
        let stop_budget = secs("fleetd.stop_budget_s");
        let stop_poll = secs("fleetd.stop_poll_s");
        let handler_timeout = secs("fleetd.handler_timeout_s");
        let release_export_check_timeout = secs("fleetd.release_export_check_timeout_s");
        let attempt_memo_timeout = secs("fleetd.attempt_memo_timeout_s");
        let attempt_age_max = secs("front.attempt_age_max_s");
        let page_hold = secs("fleetd.page_hold_s");
        let warm_poll = secs("fleetd.warm_poll_s");
        let malloc_trim = secs("fleetd.malloc_trim_s");
        let heap_census = secs("fleetd.heap_census_s");
        let handover_arm = secs("fleetd.handover_arm_s");
        let handover_adopt = secs("fleetd.handover_adopt_s");
        let watchdog = secs("fleetd.watchdog_s");
        let stop_drain_fraction = get("fleetd.stop_drain_fraction")
            .as_f64()
            .expect("checked as a fraction");
        let mut text = |key: &str| get(key).as_str().expect("checked as a file").to_owned();
        let identities_file = text("fleetd.identities_file");
        let domain_file = text("fleetd.domain_file");
        let chat_dir = text("fleetd.chat_dir");
        let heap_census_file = text("fleetd.heap_census_file");
        let handler_deadlines = get("fleetd.handler_deadlines_s")
            .as_object()
            .expect("checked as seconds by op")
            .iter()
            .map(|(op, s)| {
                (
                    op.clone(),
                    fleetd_infra::time::safe_duration_secs(s.as_f64().expect("checked")),
                )
            })
            .collect();
        let settings = Settings {
            max_connections,
            max_frame_bytes,
            max_response_bytes,
            hello_timeout,
            request_timeout,
            write_timeout,
            conn_stack_bytes,
            stop_budget,
            stop_drain_fraction,
            stop_poll,
            identities_file,
            domain_file,
            chat_dir,
            max_waits,
            handler_timeout,
            release_export_check_timeout,
            handler_deadlines,
            attempt_memo,
            attempt_memo_timeout,
            attempt_age_max,
            page_bytes,
            page_hold,
            page_held_bytes,
            handover_arm,
            handover_adopt,
            watchdog,
            ready_warm_wait,
            warm_poll,
            malloc_trim,
            heap_census,
            heap_census_file,
            heap_census_max_bytes,
            heap_census_budget,
            ledger_line_max_bytes,
            store_keep_land_settlements,
            store_keep_land_admissions,
        };
        (settings, refused)
    }
}

impl Spec {
    /// The value this key takes when the file names none, or names one its law refuses.
    fn default(&self) -> Value {
        match self.kind {
            Kind::Count { default, .. } | Kind::Millis { default, .. } => Value::from(default),
            Kind::Seconds { default, .. } | Kind::Fraction { default, .. } => Value::from(default),
            Kind::File { default } => Value::from(default),
            Kind::SecondsByOp { .. } => Value::Object(Map::new()),
        }
    }
}

/// The value a spec takes: the default when the file names none, the file's when its law takes it, else why not, in
/// gen3's words (fleetd/settings_catalog.py `value_error`; a Count or Millis is gen3's `int`, Seconds and Fraction its
/// `number`, a File its `text` beneath the state root).
fn checked(spec: &Spec, given: Option<&Value>) -> Result<Value, String> {
    let Some(v) = given else {
        return Ok(spec.default());
    };
    let key = spec.key;
    match spec.kind {
        Kind::Count { min, max, .. } | Kind::Millis { min, max, .. } => {
            let whole = match v {
                Value::Number(n) if !n.is_f64() => {
                    n.as_i64().map(i128::from).or(n.as_u64().map(i128::from))
                }
                _ => None,
            };
            let Some(n) = whole else {
                return Err(format!("{key} must be a whole number, not {}", py_repr(v)));
            };
            if n < i128::from(min) {
                Err(format!("{key} {n} is under its floor of {min}"))
            } else if n > i128::from(max) {
                Err(format!("{key} {n} is over its ceiling of {max}"))
            } else {
                Ok(Value::from(n as u64))
            }
        }
        Kind::Seconds { min, max, .. } | Kind::Fraction { min, max, .. } => {
            let Some(x) = v.as_f64().filter(|x| x.is_finite()) else {
                return Err(format!("{key} must be a finite number, not {}", py_repr(v)));
            };
            if x < min {
                Err(format!(
                    "{key} {} is under its floor of {}",
                    py_repr(v),
                    py_bound(min)
                ))
            } else if x > max {
                Err(format!(
                    "{key} {} is over its ceiling of {}",
                    py_repr(v),
                    py_bound(max)
                ))
            } else {
                Ok(Value::from(x))
            }
        }
        Kind::File { .. } => match v {
            Value::String(name) if !name.trim().is_empty() => {
                if confined(name) {
                    Ok(Value::from(name.as_str()))
                } else {
                    Err(format!(
                        "{key} {} is outside fleetd's state root: it must be a path beneath the state root, best written relative to it{}",
                        py_repr(v),
                        if key == "fleetd.chat_dir" {
                            ", because chat join confines every identity file beneath the state root and refuses any other chat dir"
                        } else {
                            ""
                        }
                    ))
                }
            }
            _ => Err(format!("{key} must be non-empty text, not {}", py_repr(v))),
        },
        Kind::SecondsByOp { min, max } => match v {
            Value::Object(by_op)
                if by_op.values().all(|s| {
                    s.as_f64()
                        .is_some_and(|x| x.is_finite() && x >= min && x <= max)
                }) =>
            {
                Ok(v.clone())
            }
            _ => Err(format!(
                "{key} must be a map of op names to seconds from {} to {}, not {}",
                py_bound(min),
                py_bound(max),
                py_repr(v)
            )),
        },
    }
}

/// A bound as gen3's catalog writes it: a whole one as an int (`85`), else as Python prints the float (`0.1`).
fn py_bound(x: f64) -> String {
    if x.fract() == 0.0 && x.abs() < 1e15 {
        format!("{}", x as i64)
    } else {
        format!("{x}")
    }
}

/// A JSON value as Python's `%r` prints what `json.loads` made of it (gen3's `value_error` quotes the value so).
fn py_repr(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::Number(n) => match (n.is_f64(), n.as_f64()) {
            (true, Some(x)) if x.fract() == 0.0 && x.abs() < 1e16 => format!("{x:.1}"),
            (true, Some(x)) => format!("{x}"),
            _ => n.to_string(),
        },
        Value::String(s) => py_str(s),
        Value::Array(items) => format!(
            "[{}]",
            items.iter().map(py_repr).collect::<Vec<_>>().join(", ")
        ),
        Value::Object(map) => format!(
            "{{{}}}",
            map.iter()
                .map(|(k, v)| format!("{}: {}", py_str(k), py_repr(v)))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// A relative path with no `..`, no empty and no absolute part: a file beneath the state root.
fn confined(name: &str) -> bool {
    let path = Path::new(name);
    !name.is_empty()
        && path.is_relative()
        && path
            .components()
            .all(|c| matches!(c, std::path::Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn with(doc: Value) -> (Settings, Vec<String>) {
        Settings::from_values(doc.as_object().unwrap())
    }

    #[test]
    fn defaults_are_gen3s() {
        let s = Settings::defaults();
        assert_eq!(s.max_connections, 64);
        // Deliberate DIVERGENCE from gen3 (ledger divergence fleetd-page-bytes-1mib): gen3's pager drew a page at half
        // the frame (8 MiB), so a full task.list --all fit one answer and the front copied all 8 MiB per call; gate 2's
        // resident steps failed on it. The default is 1 MiB so that answer pages and no single answer crosses the cap.
        assert_eq!(s.page_bytes, 1 << 20, "list pages default to 1 MiB, not gen3's 8 MiB (divergence fleetd-page-bytes-1mib)");
        assert_eq!(s.request_timeout, Duration::from_secs(5));
        assert_eq!(s.max_frame_bytes, 16 << 20);
        assert_eq!(s.ledger_line_max_bytes, fleetd_infra::lines::LINE_MAX_BYTES);
    }

    /// Gen3's front on the same values (job_c540df1900489aba08b5f99d, gen3 7ac4ceb6): each refused value reads its
    /// default and `fleet settings diff` says why, in these words.
    #[test]
    fn a_refused_value_reads_its_default_and_is_said_in_gen3s_words() {
        let (s, said) = with(json!({
            "fleetd.max_connections": "many", "fleetd.stop_budget_s": 100, "fleetd.stop_drain_fraction": 0.95,
            "fleetd.request_timeout_s": 0.05, "fleetd.page_hold_s": true, "fleetd.chat_dir": "",
            "fleetd.ready_warm_wait_ms": 1.5, "fleetd.page_bytes": 16777217u64,
        }));
        let defaults = Settings::defaults();
        assert_eq!(s.max_connections, defaults.max_connections);
        assert_eq!(s.stop_budget, defaults.stop_budget);
        assert_eq!(s.chat_dir, defaults.chat_dir);
        let mut said = said;
        said.sort();
        assert_eq!(said, vec![
            "fleetd.chat_dir: REFUSED (fleetd.chat_dir must be non-empty text, not ''); the default stands",
            "fleetd.max_connections: REFUSED (fleetd.max_connections must be a whole number, not 'many'); the default stands",
            "fleetd.page_bytes: REFUSED (fleetd.page_bytes 16777217 is over its ceiling of 16777216); the default stands",
            "fleetd.page_hold_s: REFUSED (fleetd.page_hold_s must be a finite number, not True); the default stands",
            "fleetd.ready_warm_wait_ms: REFUSED (fleetd.ready_warm_wait_ms must be a whole number, not 1.5); the default stands",
            "fleetd.request_timeout_s: REFUSED (fleetd.request_timeout_s 0.05 is under its floor of 0.1); the default stands",
            "fleetd.stop_budget_s: REFUSED (fleetd.stop_budget_s 100 is over its ceiling of 85); the default stands",
            "fleetd.stop_drain_fraction: REFUSED (fleetd.stop_drain_fraction 0.95 is over its ceiling of 0.9); the default stands",
        ]);
        assert_eq!(
            with(json!({"fleetd.max_connections": 0})).1,
            vec!["fleetd.max_connections: REFUSED (fleetd.max_connections 0 is under its floor of 1); the default stands"]
        );
        assert_eq!(
            with(json!({"fleetd.max_connections": 70000})).1,
            vec!["fleetd.max_connections: REFUSED (fleetd.max_connections 70000 is over its ceiling of 65535); the default stands"]
        );
        assert_eq!(
            with(json!({"fleetd.chat_dir": "../elsewhere"})).1,
            vec!["fleetd.chat_dir: REFUSED (fleetd.chat_dir '../elsewhere' is outside fleetd's state root: it must be a path beneath the state root, best written relative to it, because chat join confines every identity file beneath the state root and refuses any other chat dir); the default stands"]
        );
    }

    #[test]
    fn the_front_s_own_keys_keep_their_bounds() {
        let refused = |doc: Value| !with(doc).1.is_empty();
        assert!(
            refused(json!({"fleetd.max_frame_bytes": (16u64 << 20) + 1})),
            "never past the wire ceiling"
        );
        assert!(refused(json!({"fleetd.hello_timeout_s": -1})));
        assert!(refused(json!({"fleetd.identities_file": "../keys.json"})));
        assert!(refused(json!({"fleetd.identities_file": "/etc/keys.json"})));
        assert_eq!(
            with(json!({"fleetd.hello_timeout_s": 0.25}))
                .0
                .hello_timeout,
            Duration::from_millis(250)
        );
        assert!(refused(
            json!({"fleetd.handler_deadlines_s": {"chat.wait": 0}})
        ));
        assert!(refused(json!({"fleetd.handler_deadlines_s": [1]})));
        assert_eq!(
            with(json!({"fleetd.handler_deadlines_s": {"work.claim": 100}}))
                .0
                .handler_deadlines["work.claim"],
            Duration::from_secs(100)
        );
        assert!(
            refused(json!({"fleetd.page_bytes": 1024})),
            "a page holds at least 64 KiB"
        );
        let (s, said) = with(json!({"some.other.duty": true}));
        assert_eq!(
            (s.max_connections, said.len()),
            (64, 0),
            "other duties' keys are theirs"
        );
    }

    #[test]
    fn a_front_key_nobody_reads_is_left_and_said_as_gen3_says_it() {
        let doc = json!({"fleetd.max_conections": 8, "fleetd.rust_tasks": true,
                         "fleetd.ready_probe_ms": 2000, "ptyhold.enabled": true});
        assert!(
            with(doc.clone()).1.is_empty(),
            "a stored key the front does not read is no refused value"
        );
        assert_eq!(
            ignored(doc.as_object().unwrap()),
            vec![
                "fleetd.max_conections: REFUSED (fleetd.max_conections is not a settings key (fleet settings explain lists them)); the default stands".to_owned(),
                format!("fleetd.rust_tasks: IGNORED (retired: {})", retired()["fleetd.rust_tasks"]),
            ],
            "the catalog's own keys and other pieces' keys are not said"
        );
        assert!(
            catalog().contains("fleetd.max_connections") && catalog().len() > 2000,
            "the ledger's setting rows are gen3's whole catalog"
        );
        assert!(
            retired().len() >= 112
                && retired()["fleetd.rust_chat"].starts_with("retired 2026-11-29"),
            "the ledger's setting_retired rows are gen3's whole retired map, with its reasons"
        );
    }

    /// Gen3's answers for timed writes (fleetd/settings_until.py `view`), as job_bcb6dd8cc408fe3de99c4654 read them from
    /// gen3's composed front: a live deadline keeps the value, a passed one reads the prior, and a passed one with no
    /// prior leaves the key to its default.
    #[test]
    fn a_timed_write_reads_as_gen3_reads_it() {
        let doc = json!({
            "fleetd.request_timeout_s": 7, "fleetd.stop_budget_s": 9, "fleetd.hello_timeout_s": 8,
            "fleetd.max_connections": 3,
            "_settings_until": {
                "fleetd.request_timeout_s": {"value": 7, "until": 4102444800u64, "prior": 6, "prior_present": true},
                "fleetd.stop_budget_s": {"value": 9.0, "until": 1000000000, "prior": 4, "prior_present": true},
                "fleetd.hello_timeout_s": {"value": 8, "until": 1000000000, "prior": null, "prior_present": false},
                "fleetd.max_connections": {"value": 99, "until": 1000000000, "prior": 1, "prior_present": true},
            },
        });
        let view = until_view(doc.as_object().unwrap(), 1_800_000_000.0);
        assert_eq!(
            view["fleetd.request_timeout_s"],
            json!(7),
            "live until 2100"
        );
        assert_eq!(
            view["fleetd.stop_budget_s"],
            json!(4),
            "expired: the prior, 9.0 matching 9"
        );
        assert!(
            !view.contains_key("fleetd.hello_timeout_s"),
            "expired with no prior: absent"
        );
        assert_eq!(
            view["fleetd.max_connections"],
            json!(3),
            "a record for another value is not this write's"
        );
        let (s, _) = Settings::from_values(&view);
        assert_eq!(s.stop_budget, Duration::from_secs(4));
        assert_eq!(s.hello_timeout, Settings::defaults().hello_timeout);
    }

    #[test]
    fn until_view_accepts_iso_string_deadlines_and_was_priors() {
        let doc = json!({
            "fleetd.request_timeout_s": 7,
            "fleetd.stop_budget_s": 9,
            "fleetd.hello_timeout_s": 8,
            "fleetd.max_connections": 3,
            "_settings_until": {
                "fleetd.request_timeout_s": {"value": 7, "until": "2099-01-01T00:00:00Z", "was": 6},
                "fleetd.stop_budget_s": {"value": 9.0, "until": "2020-01-01T00:00:00Z", "was": 4},
                "fleetd.hello_timeout_s": {"value": 8, "until": "2020-01-01T00:00:00Z", "was": null},
                "fleetd.max_connections": {"value": 3, "until": "2020-01-01T00:00:00Z", "prior": 12, "prior_present": true},
            },
        });
        let view = until_view(doc.as_object().unwrap(), 1_800_000_000.0);
        assert_eq!(view["fleetd.request_timeout_s"], json!(7), "live ISO deadline holds value");
        assert_eq!(view["fleetd.stop_budget_s"], json!(4), "expired ISO deadline restores `was`");
        assert!(!view.contains_key("fleetd.hello_timeout_s"), "expired ISO deadline with `was: null` clears override");
        assert_eq!(view["fleetd.max_connections"], json!(12), "expired ISO deadline with `prior_present: true` restores `prior`");
    }

    /// 12-08/12-10 tooth: `fleetd.heap_census_s`, `fleetd.heap_census_file`, `fleetd.heap_census_max_bytes`, and
    /// `fleetd.heap_census_budget_ms` are real front settings, never refused as unknown keys on startup.
    #[test]
    fn heap_census_keys_are_accepted_and_not_refused() {
        let doc = json!({
            "fleetd.heap_census_s": 120,
            "fleetd.heap_census_file": "heap-census.gen5.jsonl",
            "fleetd.heap_census_max_bytes": 67_108_864u64,
            "fleetd.heap_census_budget_ms": 250,
        });
        let map = doc.as_object().unwrap();
        let (_, refused) = Settings::from_values(map);
        assert!(refused.is_empty(), "valid heap census settings must not be refused: {refused:?}");
        let ign = ignored(map);
        assert!(ign.is_empty(), "heap census settings must be recognized by SPECS, not refused as unknown: {ign:?}");
    }
}
