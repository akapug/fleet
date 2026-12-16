//! The front recorder (gen3 fleetd/frontrecord.py): every call the served front answers, written off the path as one JSON
//! line of the hour's corpus, and the canary receipt the replay's per-estate counter reads (go/replay counter.go).
//!
//! WHERE (gen3 compose.py from_settings, product_homes): the hour files are `<fleet global>/.state/frontrecord/<YYYYMMDDTHH>.jsonl`,
//! each opened with a header line ({"header": {v, home, anchor, state_root, started, first_seq}}); the receipt is
//! `<fleet global>/artifacts/fleet/gen5-record/canary.json`. The fleet global is the routed estate's `<home>/_global`; a
//! front on an explicit root that names no estate keeps both under its own global dir.
//!
//! WHAT A RECORD HOLDS (gen3's metadata-only default): seq, at, op, the caller's principal and seat ids, each request
//! member's name and encoded size, write/waits/deferred/joined (a try that joined an attempt already in the memo), a
//! `cli.run` call's ledger verb (its first word, only when a CLI ledger row holds the words), the answer's size, sha256,
//! normalized sha256 and ok. A member's
//! value or the decoded answer only for the pairs `fleetd.front_record_allow` names; a signature never. A call whose op,
//! verb, member names or string values look like a credential is written as op and the reason only. A full queue drops
//! the call, counts it, and the writer puts a gap line ({"seq", "at", "gap": n, "why"}) where it was.
//!
//! TOUCHED (gen3 behaviour not yet ported, named, never faked): gen3 names each file a call wrote with its digest, from
//! its write helpers and an audit hook. Gen5's duties report no writes to a per-call capture yet, so every record says
//! `"touched": null` with `touched_why`: unmeasured, never "touched nothing" (an empty list would replay as identical).
//!
//! NEVER IN THE WAY: `offer` runs after the answer left (one lock, two bounds, a push); hashing, redaction and the disk are the
//! writer thread's. THE CANARY: every SETTINGS_S the writer reads its settings again and, while on, rewrites the receipt
//! from enabled, observed evidence only (gen3 `_canary`): enabled seconds, calls written, errors on the call's path, carried
//! across restarts; an error starts the window again. The cap is `fleetd.front_record_canary_bytes` until
//! `fleetd.front_record_full_day` is on, then `fleetd.front_record_day_bytes`; past it the oldest hour goes first, and an hour
//! that alone passes it stops being written until the next. A cap of 0 records nothing (the rollback).

use crate::settings::{until_view, SETTINGS_FILE};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{open_no_follow, read_no_follow, read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::pyjson::{dumps, dumps_spaced, PyJson};
use fleetd_infra::regex::{python, Regex};
use fleetd_infra::time::civil_from_days;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

pub const DAY_BYTES_KEY: &str = "fleetd.front_record_day_bytes";
pub const CANARY_BYTES_KEY: &str = "fleetd.front_record_canary_bytes";
pub const FULL_DAY_KEY: &str = "fleetd.front_record_full_day";
pub const CANARY_CALLS_KEY: &str = "fleetd.front_record_canary_min_calls";
pub const ALLOW_KEY: &str = "fleetd.front_record_allow";
pub const PACK_KEY: &str = "fleetd.front_record_pack";
/// The receipt under the fleet global dir (gen3 CANARY_RECEIPT), and the clean run it needs.
pub const CANARY_RECEIPT: &str = "artifacts/fleet/gen5-record/canary.json";
pub const CANARY_S: f64 = 24.0 * 3600.0;
/// Gen3's floor when the setting reads nothing (CANARY_CALLS).
const CANARY_CALLS: u64 = 10000;
/// The receipt's shape; one of another version is not read as evidence.
pub const CANARY_VERSION: u64 = 2;
/// The record shape a replay reads.
pub const VERSION: u64 = 1;
/// Calls held for the writer before a new one is dropped and counted, and the bytes they may hold.
pub const QUEUE_MAX: usize = 4096;
pub const QUEUE_BYTES: usize = 64 << 20;
/// How often the writer reads its settings again and, while on, rewrites the receipt.
pub const SETTINGS_S: Duration = Duration::from_secs(5);
/// The journal's folder under the fleet global dir.
pub const FOLDER: &str = ".state/frontrecord";
/// The mark in the record folder naming the canary window this recorder began (`canary`), and who wrote it. In the record
/// folder, not beside the receipt: the receipt's own folder holds what gen3's holds. It is outside the day cap, which budgets
/// the hour journals and their pack sidecars only (divergence frontrecord-cap-holds-hour-files-and-sidecars).
const PRODUCER_MARK: &str = "canary-producer.json";
const PRODUCER: &str = "gen5 fleetd-front";
/// What a record says of the files its call wrote (the declared divergence above).
const TOUCHED_WHY: &str = "fleet duties do not report per-call file writes: the files this call wrote are unmeasured";
/// What an hour's pack index says (gen3 _pack): off by default; gen5 has no state packer to run when it is on.
const PACK_OFF: &str = "fleetd.front_record_pack is off: the pack copies the store and the chat rooms whole, and waits on an allowlist of its own";
const PACK_NONE: &str = "fleetd-front does not ship a state packer in fleet 0.1";

/// Ops recorded as op and reason only (gen3 REDACT_OPS).
const REDACT_OPS: [(&str, &str); 11] = [
    (fleetd_seats::identity::store::SCOPE_ISSUE, "enrolls a scope's keys"),
    (fleetd_seats::identity::store::SCOPE_RETIRE, "retires a scope's keys"),
    ("tool_secret.use", "carries a one-shot credential"),
    ("identity.add", "enrolls a key"),
    ("identity.grant", "grants on a key"),
    ("identity.revoke", "revokes a key"),
    ("identity.reconcile", "rewrites keys"),
    ("identity.bind", "binds a key to a session"),
    ("machine.key.rotate", "rotates a machine key"),
    ("meld.signer", "reads the agreement signer"),
    ("meld.agreement", "signs with the agreement key"),
];
/// A request member never written: the replay signs again with fixture keys (gen3 STRIP).
const STRIP: &str = "sig";
/// Members whose value is the server's own moment or process: compared as their name (gen3 NORMAL_KEYS).
const NORMAL_KEYS: [&str; 9] = ["ts", "at", "sig", "sign_hex", "server_time_ms", "instance_id", "pid", "age_s", "pane"];
const VERB_MEMBERS: [&str; 3] = ["verb", "words", "args"];
const VERB_WORDS: usize = 3;
const KEY_MEMBERS: [&str; 2] = ["key", "keys"];

struct Patterns {
    op: Regex,
    name: Regex,
    value: Regex,
    time_iso: Regex,
    clock: Regex,
}

/// Gen3's fixed patterns (none uses lookaround; SECRET_NAME's `auth(?!or(?!iz)|ent)` is `auth_hit`).
fn patterns() -> &'static Patterns {
    static P: OnceLock<Patterns> = OnceLock::new();
    P.get_or_init(|| {
        let re = |p: &str| python(p).expect("a fixed pattern compiles");
        Patterns {
            op: re(r"(?i)secret|credential|vault|passw|token|\bkeys?\b|\.key\b|login"),
            name: re(r"(?i)secret|token|passw|credential|private|seed|api_?key|cookie|bearer|session_key"),
            value: re(concat!(
                r"-----BEGIN [A-Z ]*PRIVATE KEY|\bsk-[A-Za-z0-9_-]{20,}|\bgh[pousr]_[A-Za-z0-9]{30,}|",
                r"\bgithub_pat_[A-Za-z0-9_]{20,}|\bxox[abprs]-[A-Za-z0-9-]{10,}|\bAKIA[0-9A-Z]{16}\b|",
                r"\beyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\."
            )),
            time_iso: re(r"\d{4}-\d{2}-\d{2}T\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?"),
            clock: re(r"\b\d{2}:\d{2}(?::\d{2})?Z\b"),
        }
    })
}

/// SECRET_NAME's `auth(?!or(?!iz)|ent)`: "auth" not followed by "ent", nor by "or" unless "iz" follows that.
fn auth_hit(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.match_indices("auth").any(|(i, _)| {
        let rest = &lower[i + 4..];
        !(rest.starts_with("ent") || (rest.starts_with("or") && !rest[2..].starts_with("iz")))
    })
}

fn secret_name(name: &str) -> bool {
    patterns().name.is_match(name) || auth_hit(name)
}

/// Every (member name, string value) under a decoded JSON value (gen3 _members); returns true if nesting exceeded 64.
fn members<'a>(value: &'a Value, depth: usize, out: &mut Vec<(&'a str, Option<&'a str>)>) -> bool {
    if depth > 64 {
        return true;
    }
    match value {
        Value::Object(map) => {
            for (name, inner) in map {
                out.push((name, inner.as_str()));
                if members(inner, depth + 1, out) {
                    return true;
                }
            }
        }
        Value::Array(items) => {
            for inner in items {
                if let Value::String(s) = inner {
                    out.push(("", Some(s)));
                } else if members(inner, depth + 1, out) {
                    return true;
                }
            }
        }
        _ => {}
    }
    false
}

/// Why this call is recorded as its op only, or None (gen3 `redaction`).
pub fn redaction(op: Option<&str>, fields: &Map<String, Value>, answer: &Value) -> Option<String> {
    let p = patterns();
    let Some(op) = op else {
        return Some("the op's name says it handles a credential".into());
    };
    if let Some((_, why)) = REDACT_OPS.iter().find(|(name, _)| *name == op) {
        return Some((*why).into());
    }
    if p.op.is_match(op) {
        return Some("the op's name says it handles a credential".into());
    }
    for name in VERB_MEMBERS {
        let words: Vec<&Value> = match fields.get(name) {
            Some(Value::String(_)) => fields.get(name).into_iter().collect(),
            Some(Value::Array(items)) => items.iter().take(VERB_WORDS).collect(),
            _ => Vec::new(),
        };
        if words.iter().any(|w| w.as_str().is_some_and(|w| p.op.is_match(w))) {
            return Some("the call's verb says it handles a credential".into());
        }
    }
    for name in KEY_MEMBERS {
        let keys: Vec<&Value> = match fields.get(name) {
            Some(Value::String(_)) => fields.get(name).into_iter().collect(),
            Some(Value::Array(items)) => items.iter().collect(),
            _ => Vec::new(),
        };
        if keys.iter().any(|k| k.as_str().is_some_and(secret_name)) {
            return Some("a setting named like a credential".into());
        }
    }
    let request = Value::Object(fields.clone());
    // `chat.wait`'s `token` member is the wake plane's cursor (gen3 chatread/wake.py `Plane.token`,
    // "instance:gen"), never a credential: gen3's SECRET_NAME matched it and every chat.wait record of the
    // 03Z hour was op-and-reason only, invisible to handler-deadline accounting
    // (lane/gen5-d19-abandoned-withdraw-1205). The exemption is the op's own member name; the value-shape
    // check below still runs, so a real key-shaped value under it still redacts.
    let wait_cursor = op == "chat.wait";
    for (side, doc) in [("request", &request), ("answer", answer)] {
        let mut found = Vec::new();
        if members(doc, 0, &mut found) {
            return Some(format!("a {side} value is too deeply nested to inspect"));
        }
        for (name, text) in found {
            if !name.is_empty() && secret_name(name) && !(wait_cursor && name == "token") {
                return Some(format!("a {side} member named like a credential"));
            }
            if text.is_some_and(|t| !t.is_empty() && p.value.is_match(t)) {
                return Some(format!("a {side} value shaped like a credential"));
            }
        }
    }
    None
}

/// A decoded JSON value as a replay compares it (gen3 `normalize`): NORMAL_KEYS' values as their names, the clock in
/// strings as <time> and <clock>, the fleet home's own path as <home>.
pub fn normalize(value: &Value, home: &str) -> Value {
    match value {
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(name, inner)| {
                    let norm = if NORMAL_KEYS.contains(&name.as_str()) {
                        Value::String(format!("<{name}>"))
                    } else {
                        normalize(inner, home)
                    };
                    (normalize_str(name, home), norm)
                })
                .collect(),
        ),
        Value::Array(items) => Value::Array(items.iter().map(|v| normalize(v, home)).collect()),
        Value::String(s) => Value::String(normalize_str(s, home)),
        other => other.clone(),
    }
}

fn normalize_str(s: &str, home: &str) -> String {
    let mut out = if !home.is_empty() && s.contains(home) { s.replace(home, "<home>") } else { s.to_owned() };
    if out.bytes().any(|b| b.is_ascii_digit()) {
        let p = patterns();
        out = p.time_iso.replace_all(&out, "<time>").into_owned();
        out = p.clock.replace_all(&out, "<clock>").into_owned();
    }
    out
}

/// Gen3 `_canonical`: sorted keys, no spaces, UTF-8.
fn canonical(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// The call's UTC hour, as an hour file is named (gen3 `hour_of`).
pub fn hour_of(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    format!("{y:04}{m:02}{d:02}T{:02}", secs.rem_euclid(86400) / 3600)
}

/// An hour file's name: `\A\d{8}T\d{2}\.jsonl\Z` (gen3 HOUR).
fn is_hour(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 17
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..11].iter().all(u8::is_ascii_digit)
        && &b[11..] == b".jsonl"
}

/// The folder touched paths are named from (gen3 `anchor`): the home, or the state root when the home sits inside it.
fn anchor(home: &str, state_root: &str) -> String {
    if home != state_root && home.starts_with(&format!("{state_root}/")) {
        state_root.to_owned()
    } else {
        home.to_owned()
    }
}

fn now() -> f64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs_f64()).unwrap_or(0.0)
}

fn round_to(x: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (x * scale).round() / scale
}

/// Gen3's catalog entry for a key (fleetd/defaults.d), as gen5's shipped copy holds it.
fn catalog_entry(key: &str) -> Option<&'static Value> {
    static CATALOG: OnceLock<Value> = OnceLock::new();
    CATALOG
        .get_or_init(|| serde_json::from_str(fleetd_store::settings::catalog::SHIPPED_FLEET_JSON).unwrap_or(Value::Null))
        .get("keys")?
        .get(key)
}

/// A key as the front reads it: its stored value when it is of the catalog's type and inside its bounds, its default
/// when no override names it, and None when the override names a value the catalog's law refuses.
fn setting(stored: &Map<String, Value>, key: &str) -> Option<Value> {
    let entry = catalog_entry(key)?;
    let Some(value) = stored.get(key) else {
        return entry.get("default").cloned();
    };
    let ok = match entry.get("type").and_then(Value::as_str) {
        Some("int") => value.as_i64().is_some_and(|n| {
            entry.get("min").and_then(Value::as_i64).is_none_or(|min| n >= min)
                && entry.get("max").and_then(Value::as_i64).is_none_or(|max| n <= max)
        }),
        Some("bool") => value.is_boolean(),
        Some("words") => value.as_array().is_some_and(|w| w.iter().all(Value::is_string)),
        _ => true,
    };
    ok.then(|| value.clone())
}

/// What the writer reads every SETTINGS_S.
struct Knobs {
    cap: u64,
    allow: HashSet<String>,
    min_calls: u64,
    pack: bool,
}

impl Knobs {
    /// The recorder's settings, failing CLOSED: an override file that exists and does not read as a JSON object, or a
    /// recorder key whose override the catalog's law refuses, is a cap of 0, so nothing is recorded until they read again.
    /// No file at all is the shipped defaults. (Gen3 falls back to the shipped default, recording on, in both cases:
    /// fleetd/settings_products.py _pick_doc; divergence frontrecord-unread-settings-record-nothing.)
    fn read(file: &Path) -> Knobs {
        let off = Knobs { cap: 0, allow: HashSet::new(), min_calls: CANARY_CALLS, pack: false };
        let stored = match read_regular(file) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(map)) => until_view(&map, now()),
                _ => return off,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(_) => return off,
        };
        let read = || -> Option<Knobs> {
            let day = setting(&stored, DAY_BYTES_KEY)?.as_u64()?;
            let canary = setting(&stored, CANARY_BYTES_KEY)?.as_u64()?;
            let full_day = setting(&stored, FULL_DAY_KEY)?.as_bool()?;
            let allow = setting(&stored, ALLOW_KEY)?.as_array()?.iter().map(|s| s.as_str().map(str::to_owned)).collect::<Option<_>>()?;
            let min_calls = setting(&stored, CANARY_CALLS_KEY)?.as_u64()?.max(1);
            let pack = setting(&stored, PACK_KEY)?.as_bool()?;
            Some(Knobs { cap: if full_day { day } else { day.min(canary) }, allow, min_calls, pack })
        };
        read().unwrap_or(off)
    }
}

/// Where a recorder writes and what it reads.
pub struct Paths {
    pub folder: PathBuf,
    pub receipt: Option<PathBuf>,
    pub settings: PathBuf,
    pub home: String,
    pub state_root: String,
}

impl Paths {
    /// The served front's: under the routed estate's `<home>/_global` (gen3 from_settings), else under `global`.
    pub fn for_front(global: &Path, state_root: &Path) -> Paths {
        let (fleet_global, home) = match crate::listen::home_from_global(global) {
            Some(home) => (home.join("_global"), home.to_path_buf()),
            None => (global.to_path_buf(), global.to_path_buf()),
        };
        Paths {
            folder: fleet_global.join(FOLDER),
            receipt: Some(fleet_global.join(CANARY_RECEIPT)),
            settings: global.join(SETTINGS_FILE),
            home: home.to_string_lossy().into_owned(),
            state_root: state_root.to_string_lossy().into_owned(),
        }
    }
}

/// What a thread read while serving one call (task/13906, gate 2's red leg).
///
/// `rchar` counts bytes the CALLING THREAD got back from read(2), page-cache hits included; `syscalls` is its
/// syscr + syscw. Both are deltas around the handler, so a warm process does not report the whole file again.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallIo {
    pub rchar: u64,
    pub syscalls: u64,
    /// Whether both snapshots existed. A zero delta is a real reading; an absent snapshot is not, and the writer
    /// leaves the fields out rather than writing a zero that would mean "read nothing" when it means "unmeasured".
    pub filled: bool,
}

/// One reading of the calling thread's own counters (`/proc/thread-self/io`: rchar, syscr, syscw).
///
/// Per THREAD, not per process. `/proc/<pid>/io` and `/proc/self/io` BOTH sum every thread in the process — `self`
/// resolves to the thread GROUP, not the calling thread — which with ~200 request threads born and dying a minute
/// would give every record everybody's reads, the very thing this counter exists to avoid. `/proc/thread-self/io`
/// is the CALLING THREAD's own numbers (task/13906, meta's correction; the tooth in tests/io_per_call.rs proves it:
/// a second thread reading 5 MB during the call leaves this counter untouched, and the wrong path would show ~5 MB).
/// A thread that cannot read it (a non-Linux host, a hardened /proc) gets `None` and the record simply carries no
/// counter — the measurement is absent, never wrong.
pub fn call_io_snapshot() -> Option<CallIo> {
    // fail-open-allow: a counter that does not read is left out of the record, never a zero; /proc/thread-self is a link, which the checked reader does not follow
    let text = std::fs::read_to_string("/proc/thread-self/io").ok()?;
    let mut rchar = None;
    let mut reads = None;
    let mut writes = None;
    for line in text.lines() {
        let (key, value) = line.split_once(':')?;
        match key.trim() {
            "rchar" => rchar = value.trim().parse::<u64>().ok(),
            "syscr" => reads = value.trim().parse::<u64>().ok(),
            "syscw" => writes = value.trim().parse::<u64>().ok(),
            _ => {}
        }
    }
    Some(CallIo {
        rchar: rchar?,
        syscalls: reads? + writes?,
        filled: true,
    })
}

/// `after` minus `before`, never below zero: the counters are monotonic, but a thread that died and had its tid
/// reused between the two reads would otherwise hand back a negative. A missing reading is a zero delta, which the
/// writer then leaves out of the record rather than reporting as "read nothing".
impl CallIo {
    pub fn delta(before: Option<CallIo>, after: Option<CallIo>) -> CallIo {
        match (before, after) {
            (Some(a), Some(b)) => CallIo {
                rchar: b.rchar.saturating_sub(a.rchar),
                syscalls: b.syscalls.saturating_sub(a.syscalls),
                filled: true,
            },
            _ => CallIo::default(),
        }
    }
}

/// One answered call, as the server hands it over after the answer left.
pub struct Offer {
    pub op: Option<String>,
    /// The request as its handler saw it, its proof never.
    pub fields: Map<String, Value>,
    /// (principal id, seat id) of an authenticated caller.
    pub caller: Option<(String, Option<String>)>,
    /// The answer's bytes as they were written.
    pub body: Vec<u8>,
    pub request_bytes: usize,
    pub write: bool,
    pub waits: bool,
    /// The call staged work its answer's delivery settles (gen3 a hook's `_after`).
    pub deferred: bool,
    /// The try joined an attempt already running or finished in the front's attempts memo (never started a second run).
    pub joined: bool,
    /// The routed CLI verb (`words[0]`) for a `cli.run` call whose verb matched a registered duty.
    pub verb: Option<String>,
    /// What the handler read while serving this call (task/13906). Absent fields are unmeasured, never zero.
    pub io: Option<CallIo>,
}

#[derive(Default)]
struct Queue {
    items: VecDeque<(f64, Offer)>,
    held: usize,
    gap: u64,
    closed: bool,
    busy: bool,
}

struct Shared {
    paths: Paths,
    period: Duration,
    on: AtomicBool,
    queue: Mutex<Queue>,
    ready: Condvar,
    offer_errors: AtomicU64,
    counts: Mutex<BTreeMap<String, u64>>,
    hour_files: AtomicUsize,
    allow_len: AtomicUsize,
    cap_bytes: AtomicU64,
}

impl Shared {
    fn bump(&self, name: &str, by: u64) {
        *self.counts.lock().unwrap_or_else(|e| e.into_inner()).entry(name.to_owned()).or_default() += by;
    }

    fn count(&self, name: &str) -> u64 {
        self.counts.lock().unwrap_or_else(|e| e.into_inner()).get(name).copied().unwrap_or(0)
    }
}

/// A bounded queue of answered calls and the thread that writes them as the hour's corpus.
pub struct Recorder {
    shared: Arc<Shared>,
    writer: Mutex<Option<Writer>>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl Recorder {
    /// A recorder over `paths`, its settings read once now; `start` runs its writer.
    pub fn new(paths: Paths, period: Duration) -> Recorder {
        let knobs = Knobs::read(&paths.settings);
        let shared = Arc::new(Shared {
            paths,
            period,
            on: AtomicBool::new(knobs.cap > 0),
            queue: Mutex::new(Queue::default()),
            ready: Condvar::new(),
            offer_errors: AtomicU64::new(0),
            counts: Mutex::new(BTreeMap::new()),
            hour_files: AtomicUsize::new(0),
            allow_len: AtomicUsize::new(knobs.allow.len()),
            cap_bytes: AtomicU64::new(knobs.cap),
        });
        let writer = Writer::new(Arc::clone(&shared), knobs);
        Recorder { shared, writer: Mutex::new(Some(writer)), thread: Mutex::new(None) }
    }

    /// Whether a call is recorded: a cap of 0 copies nothing on the call's path.
    pub fn on(&self) -> bool {
        self.shared.on.load(Ordering::Relaxed)
    }

    pub fn start(&self) -> std::io::Result<()> {
        let Some(writer) = self.writer.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return Ok(());
        };
        let handle = std::thread::Builder::new().name("front-record".into()).spawn(move || writer.run())?;
        *self.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        Ok(())
    }

    /// Queue one answered call. Never blocks past one lock; true when queued. Past QUEUE_MAX calls or QUEUE_BYTES the
    /// call is dropped and counted, and the writer puts a gap line where it was.
    pub fn offer(&self, offer: Offer) -> bool {
        if !self.on() {
            return false;
        }
        let size = offer.body.len().saturating_add(offer.request_bytes);
        let Ok(mut q) = self.shared.queue.lock() else {
            self.shared.offer_errors.fetch_add(1, Ordering::Relaxed);
            return false;
        };
        if q.closed {
            return false;
        }
        if q.items.len() >= QUEUE_MAX || q.held.saturating_add(size) > QUEUE_BYTES {
            q.gap += 1;
            drop(q);
            self.shared.bump("dropped_queue", 1);
            return false;
        }
        q.items.push_back((now(), offer));
        q.held += size;
        self.shared.ready.notify_one();
        true
    }

    /// Wait until every queued call is written.
    pub fn flush(&self, patience: Duration) -> bool {
        let until = Instant::now().checked_add(patience);
        while until.is_none_or(|u| Instant::now() < u) {
            {
                let q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                if q.items.is_empty() && !q.busy {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        false
    }

    /// Stop taking calls, write what is queued, and end the writer.
    pub fn close(&self) {
        {
            let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            q.closed = true;
            self.shared.ready.notify_all();
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
    }

    /// The recorder's counters (written, dropped_queue, dropped_cap, hours_deleted, redacted, ...).
    #[cfg(test)]
    fn counts(&self) -> BTreeMap<String, u64> {
        let mut out = self.shared.counts.lock().unwrap_or_else(|e| e.into_inner()).clone();
        out.insert("offer_errors".into(), self.shared.offer_errors.load(Ordering::Relaxed));
        out
    }

    /// Live `(queue_items, queue_bytes, counts_len, writer_sizes_len, allow_len, cap_bytes)` for the heap census.
    pub(crate) fn census_counts(&self) -> (usize, usize, usize, usize, usize, u64) {
        let (items, held) = {
            let q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
            (q.items.len(), q.held)
        };
        let counts = self
            .shared
            .counts
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len();
        (
            items,
            held,
            counts,
            self.shared.hour_files.load(Ordering::Relaxed),
            self.shared.allow_len.load(Ordering::Relaxed),
            self.shared.cap_bytes.load(Ordering::Relaxed),
        )
    }
}

/// The writer thread's state: the open hour, the folder's sizes, the seq, and the canary's last reads.
struct Writer {
    shared: Arc<Shared>,
    knobs: Knobs,
    anchor: String,
    file: Option<File>,
    hour: Option<String>,
    sizes: BTreeMap<String, u64>,
    stopped_hour: Option<String>,
    seq: u64,
    canary_last: Option<f64>,
    canary_written: u64,
    canary_errors: u64,
}

impl Writer {
    fn new(shared: Arc<Shared>, knobs: Knobs) -> Writer {
        let anchor = anchor(&shared.paths.home, &shared.paths.state_root);
        Writer {
            shared,
            knobs,
            anchor,
            file: None,
            hour: None,
            sizes: BTreeMap::new(),
            stopped_hour: None,
            seq: 0,
            canary_last: None,
            canary_written: 0,
            canary_errors: 0,
        }
    }

    fn run(mut self) {
        // Nothing is created here: the folder is made by the first line written (`rotate`), so a recorder that is off
        // leaves no output (gen3 made the folder at the writer's start; divergence frontrecord-off-creates-nothing).
        self.scan();
        let period = self.shared.period;
        let mut read_at = Instant::now();
        loop {
            let (batch, gap) = {
                let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                // Gen3's wait: a full SETTINGS_S each time, so a tick is at least SETTINGS_S after the last.
                while q.items.is_empty() && !q.closed && read_at.elapsed() < period {
                    q = self.shared.ready.wait_timeout(q, period).unwrap_or_else(|e| e.into_inner()).0;
                }
                if q.closed && q.items.is_empty() {
                    return;
                }
                let batch: Vec<(f64, Offer)> = q.items.drain(..).collect();
                q.held = 0;
                q.busy = !batch.is_empty();
                (batch, std::mem::take(&mut q.gap))
            };
            if read_at.elapsed() >= period {
                read_at = Instant::now();
                self.tick(now());
            }
            if gap > 0 {
                self.write(now(), vec![("gap", PyJson::int(gap as i64)), ("why", PyJson::str("the queue was full"))]);
            }
            for (at, offer) in batch {
                let doc = self.record(offer);
                self.write(at, doc);
            }
            self.shared.queue.lock().unwrap_or_else(|e| e.into_inner()).busy = false;
        }
    }

    /// Every SETTINGS_S: read the settings again and, while on, rewrite the receipt.
    fn tick(&mut self, now: f64) {
        self.knobs = Knobs::read(&self.shared.paths.settings);
        self.shared.on.store(self.knobs.cap > 0, Ordering::Relaxed);
        self.shared.allow_len.store(self.knobs.allow.len(), Ordering::Relaxed);
        self.shared.cap_bytes.store(self.knobs.cap, Ordering::Relaxed);
        if self.knobs.cap > 0 {
            self.canary(now);
        } else {
            // Off ends the enabled interval: the next on-tick starts a new one, so time off is never counted as enabled
            // (gen3 keeps its last tick across off and counts up to two SETTINGS_S of it; divergence
            // frontrecord-canary-off-time-not-enabled).
            self.canary_last = None;
        }
    }

    fn allowed(&self, op: &str, member: &str) -> bool {
        self.knobs.allow.contains(&format!("{op}:{member}")) || (member != "answer" && self.knobs.allow.contains(&format!("{op}:*")))
    }

    /// One call's record, its members in gen3's order (gen3 `_record`).
    fn record(&self, offer: Offer) -> Vec<(&'static str, PyJson)> {
        let answer: Option<Value> = serde_json::from_slice(&offer.body).ok();
        let op = offer.op.as_deref();
        let why = match &answer {
            Some(answer) => redaction(op, &offer.fields, answer),
            None => Some("the answer does not decode".to_owned()),
        };
        if let Some(why) = why {
            self.shared.bump(&format!("redacted: {why}"), 1);
            return vec![("op", PyJson::opt(op)), ("redacted", PyJson::Str(why))];
        }
        let answer = answer.unwrap_or(Value::Null);
        let op = op.unwrap_or_default();
        let mut doc = vec![("op", PyJson::str(op))];
        if let Some(verb) = offer.verb.as_deref().filter(|v| !v.is_empty()) {
            doc.push(("verb", PyJson::str(verb)));
        }
        if let Some((principal, seat)) = &offer.caller {
            doc.push(("principal", PyJson::str(principal)));
            doc.push(("seat", PyJson::opt(seat.as_deref())));
        }
        let members = offer.fields.iter().filter(|(name, _)| name.as_str() != "op");
        doc.push(("fields", PyJson::Object(members.clone().map(|(n, v)| (n.clone(), PyJson::int(canonical(v).len() as i64))).collect())));
        let values: Vec<(String, PyJson)> = members
            .clone()
            .filter(|(name, _)| name.as_str() != STRIP && self.allowed(op, name))
            .map(|(n, v)| (n.clone(), PyJson::from(v)))
            .collect();
        if !values.is_empty() {
            doc.push(("values", PyJson::Object(values)));
        }
        if offer.fields.contains_key(STRIP) {
            doc.push(("stripped", PyJson::Array(vec![PyJson::str(STRIP)])));
        }
        doc.push(("write", PyJson::Bool(offer.write)));
        if offer.waits {
            doc.push(("waits", PyJson::Bool(true)));
        }
        if offer.deferred {
            doc.push(("deferred", PyJson::Bool(true)));
        }
        if offer.joined {
            doc.push(("joined", PyJson::Bool(true)));
        }
        doc.push(("answer_bytes", PyJson::int(offer.body.len() as i64)));
        // Gate 2's per-call reads (task/13906): what the handler's own thread read, and how many syscalls it made.
        // Left out entirely when unmeasured, so a record without them is "this front could not tell us", never
        // "this call read nothing".
        if let Some(io) = offer.io.as_ref().filter(|io| io.filled) {
            doc.push(("read_bytes", PyJson::int(io.rchar as i64)));
            doc.push(("syscalls", PyJson::int(io.syscalls as i64)));
        }
        doc.push(("answer_sha256", PyJson::Str(sha256_hex(&offer.body))));
        doc.push(("answer_norm", PyJson::Str(sha256_hex(&canonical(&normalize(&answer, &self.anchor))))));
        doc.push(("answer_ok", answer.get("ok").map_or(PyJson::Null, PyJson::from)));
        if self.allowed(op, "answer") {
            doc.push(("answer", PyJson::from(&answer)));
        }
        doc.push(("touched", PyJson::Null));
        doc.push(("touched_why", PyJson::str(TOUCHED_WHY)));
        doc
    }

    /// Append one line under the next seq (gen3 `_write`): rotated at the hour, held under the cap.
    fn write(&mut self, at: f64, doc: Vec<(&'static str, PyJson)>) {
        let hour = hour_of(at);
        // Off first, then the hour: a recorder that is off opens no hour file and writes no header or pack index.
        if self.knobs.cap == 0 || self.stopped_hour.as_deref() == Some(hour.as_str()) {
            return self.shared.bump("dropped_cap", 1);
        }
        if self.hour.as_deref() == Some(hour.as_str()) && self.file.is_none() {
            return self.shared.bump("writer_errors", 1);
        }
        let call = doc.first().is_some_and(|(k, _)| *k == "op");
        let seq = self.seq + 1;
        let mut pairs = vec![("seq".to_owned(), PyJson::int(seq as i64)), ("at".to_owned(), PyJson::Float(round_to(at, 6)))];
        pairs.extend(doc.into_iter().map(|(k, v)| (k.to_owned(), v)));
        let line = dumps(&PyJson::Object(pairs)) + "\n";
        // Reserve the header and pack index with the first row, but do not charge that reservation as a write.
        let opening = (self.hour.as_deref() != Some(hour.as_str())).then(|| self.opening(&hour));
        let row_bytes = line.len() as u64;
        let need = row_bytes + opening.as_ref().map_or(0, |(header, index)| (header.len() + index.len()) as u64);
        let name = format!("{hour}.jsonl");
        if self.total().saturating_add(need) > self.knobs.cap {
            // Trimming cannot reclaim the target hour's own files. Do not evict history for an impossible reservation.
            if self.sizes.get(&name).copied().unwrap_or(0).saturating_add(need) <= self.knobs.cap {
                self.trim(&hour, need);
            }
            if self.total().saturating_add(need) > self.knobs.cap {
                self.stopped_hour = Some(hour);
                return self.shared.bump("dropped_cap", 1);
            }
        }
        if let Some((header, index)) = opening {
            self.rotate(&hour, &header, &index);
            if self.file.is_some() && self.total().saturating_add(row_bytes) > self.knobs.cap {
                self.stopped_hour = Some(hour);
                return self.shared.bump("dropped_cap", 1);
            }
        }
        if !self.file.as_mut().is_some_and(|f| f.write_all(line.as_bytes()).is_ok()) {
            // A failed write_all can still leave a prefix. Charge it and stop appending to this handle.
            self.file = None;
            self.refresh_size(&name);
            return self.shared.bump("writer_errors", 1);
        }
        self.seq = seq;
        *self.sizes.entry(name).or_default() += row_bytes;
        self.shared.hour_files.store(self.sizes.len(), Ordering::Relaxed);
        self.shared.bump("written", 1);
        if call {
            self.shared.bump("written_calls", 1);
        }
    }

    fn total(&self) -> u64 {
        self.sizes.values().copied().fold(0, u64::saturating_add)
    }

    fn hour_paths(name: &str) -> [String; 3] {
        let stem = name.strip_suffix(".jsonl").expect("an hour key ends in .jsonl");
        [name.to_owned(), format!("{stem}.pack.json"), format!("{stem}.pack.log")]
    }

    /// Measure what actually survived; an unreadable size is not evidence of free space.
    fn refresh_size(&mut self, name: &str) {
        let mut bytes: Option<u64> = None;
        for path in Self::hour_paths(name) {
            let len = match fs::symlink_metadata(self.shared.paths.folder.join(path)) {
                Ok(meta) => meta.len(),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => u64::MAX,
            };
            bytes = Some(bytes.unwrap_or(0).saturating_add(len));
        }
        if let Some(bytes) = bytes {
            self.sizes.insert(name.to_owned(), bytes);
        } else {
            self.sizes.remove(name);
        }
        self.shared.hour_files.store(self.sizes.len(), Ordering::Relaxed);
    }

    /// Delete the oldest hours (never `hour`, the one being written) until `need` more bytes fit under the cap.
    fn trim(&mut self, hour: &str, need: u64) {
        let current = format!("{hour}.jsonl");
        let names: Vec<String> = self.sizes.keys().cloned().collect();
        for name in names {
            if self.total().saturating_add(need) <= self.knobs.cap {
                return;
            }
            if name == current {
                continue;
            }
            for path in Self::hour_paths(&name) {
                match fs::remove_file(self.shared.paths.folder.join(&path)) {
                    Ok(()) => (),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                    Err(_) => {
                        self.shared.bump("writer_errors", 1);
                        continue;
                    }
                }
                if path == name && name.strip_suffix(".jsonl") == self.hour.as_deref() {
                    self.file = None;
                    self.hour = None;
                }
            }
            self.refresh_size(&name);
            if !self.sizes.contains_key(&name) {
                self.shared.bump("hours_deleted", 1);
            }
        }
    }

    /// The header line and pack index a new hour opens with (gen3 `_rotate`, `_pack`).
    fn opening(&self, hour: &str) -> (String, String) {
        let paths = &self.shared.paths;
        let header = PyJson::obj([(
            "header",
            PyJson::obj([
                ("v", PyJson::int(VERSION as i64)),
                ("home", PyJson::str(&paths.home)),
                ("anchor", PyJson::str(&self.anchor)),
                ("state_root", PyJson::str(&paths.state_root)),
                ("started", PyJson::Float(round_to(now(), 3))),
                ("first_seq", PyJson::int(self.seq as i64 + 1)),
            ]),
        )]);
        let why = if self.knobs.pack { PACK_NONE } else { PACK_OFF };
        let index = PyJson::obj([("hour", PyJson::str(hour)), ("pack", PyJson::Null), ("why", PyJson::str(why))]);
        (dumps(&header) + "\n", dumps_spaced(&index))
    }

    /// Open the hour and account for its actual file sizes, including a partial header or a replaced index.
    fn rotate(&mut self, hour: &str, header: &str, index: &str) {
        self.hour = Some(hour.to_owned());
        let name = format!("{hour}.jsonl");
        let folder = &self.shared.paths.folder;
        let _ = fs::DirBuilder::new().mode(0o700).recursive(true).create(folder);
        self.file = open_no_follow(&folder.join(&name), OpenOptions::new().append(true).create(true).mode(0o600), true)
            .ok()
            .filter(|f| f.metadata().is_ok_and(|m| m.is_file()));
        if self.file.as_mut().is_some_and(|f| f.write_all(header.as_bytes()).is_ok()) {
            if replace_atomic(&folder.join(format!("{hour}.pack.json")), index.as_bytes(), ReplaceOptions { mode: 0o600 }).is_err() {
                self.shared.bump("writer_errors", 1);
            }
        } else {
            self.file = None;
        }
        self.refresh_size(&name);
    }

    /// The folder's hour sizes (including surviving pack sidecars) and the seq the newest JSONL ended at.
    fn scan(&mut self) {
        let mut names: Vec<String> = fs::read_dir(&self.shared.paths.folder)
            .map(|d| {
                d.filter_map(|e| e.ok())
                    .filter_map(|e| e.file_name().into_string().ok())
                    .map(|name| match name.strip_suffix(".pack.json").or_else(|| name.strip_suffix(".pack.log")) {
                        Some(hour) => format!("{hour}.jsonl"),
                        None => name,
                    })
                    .filter(|n| is_hour(n))
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names.dedup();
        for name in &names {
            self.refresh_size(name);
        }
        self.seq = names.iter().rev().find_map(|name| last_seq(&self.shared.paths.folder.join(name))).unwrap_or(0);
    }

    /// Rewrite the receipt from enabled, observed evidence only (gen3 `_canary`, review hold dbcb662d9c5e).
    ///
    /// Three ways gen5's receipt is stricter than gen3's, so a pass is evidence of this recorder alone (divergence
    /// frontrecord-canary-gen5-evidence-only): `calls` counts call records, never gap lines; a dropped call (each gap's
    /// count) and a writer failure are errors on the call's path beside gen3's offer and read-back errors; and a receipt
    /// carries its history on only when this recorder began its window (the producer mark in the record folder names the
    /// window_start it began), so a receipt another producer wrote (gen3's front on the same home) starts a new window.
    fn canary(&mut self, now: f64) {
        let Some(receipt) = self.shared.paths.receipt.clone() else {
            return;
        };
        let mark_path = self.shared.paths.folder.join(PRODUCER_MARK);
        let began: Option<Value> = read_regular(&mark_path)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(|m| m.get("producer").and_then(Value::as_str) == Some(PRODUCER))
            .and_then(|m| m.get("window_start").cloned());
        let held = read_regular(&receipt)
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
            .filter(|v| fleetd_infra::json::py_eq_int(v.get("v"), CANARY_VERSION as i64))
            .filter(|v| began.is_some() && v.get("window_start") == began.as_ref())
            .unwrap_or(Value::Null);
        let mut enabled_s = held.get("enabled_s").and_then(Value::as_f64).unwrap_or(0.0);
        let mut calls = held.get("calls").and_then(Value::as_f64).unwrap_or(0.0) as u64;
        let mut errors_total = held.get("errors_total").and_then(Value::as_f64).unwrap_or(0.0) as u64;
        let mut window_start = held.get("window_start").filter(|w| w.is_number()).map_or(PyJson::Float(now), PyJson::from);
        if let Some(last) = self.canary_last {
            enabled_s += (now - last).clamp(0.0, 2.0 * self.shared.period.as_secs_f64());
        }
        self.canary_last = Some(now);
        let written = self.shared.count("written_calls");
        calls += written.saturating_sub(self.canary_written);
        self.canary_written = written;
        let errors = self.shared.offer_errors.load(Ordering::Relaxed)
            + ["readback_errors", "dropped_queue", "writer_errors"].iter().map(|k| self.shared.count(k)).sum::<u64>();
        let new_errors = errors.saturating_sub(self.canary_errors);
        self.canary_errors = errors;
        if new_errors > 0 {
            errors_total += new_errors;
            (enabled_s, calls, window_start) = (0.0, 0, PyJson::Float(now));
        }
        let floor = self.knobs.min_calls.max(1);
        let verdict = if enabled_s >= CANARY_S && calls >= floor {
            format!("pass: {:.1} h enabled, {calls} calls observed, 0 recorder errors on the call's path", enabled_s / 3600.0)
        } else {
            format!(
                "pending: {:.2} h of {} h enabled, {calls} of {floor} calls observed, 0 errors since the window began",
                enabled_s / 3600.0,
                (CANARY_S / 3600.0) as u64
            )
        };
        // json.dumps(doc, sort_keys=True): the members in sorted order, Python's default separators.
        let doc = PyJson::obj([
            ("at", PyJson::Float(now)),
            ("calls", PyJson::int(calls as i64)),
            ("enabled_s", PyJson::Float(round_to(enabled_s, 3))),
            ("errors_total", PyJson::int(errors_total as i64)),
            ("key", PyJson::str(FULL_DAY_KEY)),
            ("min_calls", PyJson::int(floor as i64)),
            ("v", PyJson::int(CANARY_VERSION as i64)),
            ("verdict", PyJson::Str(verdict)),
            ("window_start", window_start.clone()),
        ]);
        let mark = serde_json::json!({"producer": PRODUCER, "window_start": serde_json::from_str::<Value>(&dumps(&window_start)).unwrap_or(Value::Null)});
        if began.as_ref() != mark.get("window_start") {
            let _ = fs::DirBuilder::new().mode(0o700).recursive(true).create(&self.shared.paths.folder);
            let _ = replace_atomic(&mark_path, mark.to_string().as_bytes(), ReplaceOptions { mode: 0o600 });
        }
        if let Some(parent) = receipt.parent() {
            let _ = fs::DirBuilder::new().mode(0o700).recursive(true).create(parent);
        }
        let _ = replace_atomic(&receipt, dumps_spaced(&doc).as_bytes(), ReplaceOptions { mode: 0o600 });
    }
}

/// The seq of the last whole record line of an hour file, read from its last 64 KiB (gen3 `_last_seq`).
fn last_seq(path: &Path) -> Option<u64> {
    let (tail, _) = read_no_follow(path, 1 << 16, true).ok()?;
    tail.split(|b| *b == b'\n')
        .rev()
        .filter_map(|line| serde_json::from_slice::<Value>(line).ok())
        .find_map(|doc| doc.get("seq").and_then(Value::as_u64))
}


#[cfg(test)]
mod tests {
    use super::*;

    struct Rig {
        dir: PathBuf,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn rig(tag: &str, settings: Value) -> Rig {
        let dir = std::env::temp_dir().join(format!("g5recu{tag}{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new().mode(0o700).recursive(true).create(&dir).unwrap();
        fs::write(dir.join(SETTINGS_FILE), settings.to_string()).unwrap();
        Rig { dir }
    }

    impl Rig {
        fn paths(&self) -> Paths {
            Paths {
                folder: self.dir.join("rec"),
                receipt: Some(self.dir.join("_global").join(CANARY_RECEIPT)),
                settings: self.dir.join(SETTINGS_FILE),
                home: self.dir.to_string_lossy().into_owned(),
                state_root: self.dir.to_string_lossy().into_owned(),
            }
        }

        fn recorder(&self, period: Duration) -> Recorder {
            Recorder::new(self.paths(), period)
        }

        fn lines(&self) -> Vec<Value> {
            let mut names: Vec<PathBuf> = fs::read_dir(self.dir.join("rec"))
                .map(|d| d.filter_map(|e| e.ok()).map(|e| e.path()).collect())
                .unwrap_or_default();
            names.retain(|p| p.extension().is_some_and(|e| e == "jsonl"));
            names.sort();
            names
                .iter()
                .flat_map(|n| String::from_utf8(read_regular(n).unwrap()).unwrap().lines().filter_map(|l| serde_json::from_str(l).ok()).collect::<Vec<Value>>())
                .collect()
        }

        fn receipt(&self) -> Value {
            serde_json::from_slice(&read_regular(&self.dir.join("_global").join(CANARY_RECEIPT)).unwrap()).unwrap()
        }
    }

    fn ping(n: usize) -> Offer {
        let mut fields = Map::new();
        fields.insert("op".into(), Value::from("ping"));
        fields.insert("n".into(), Value::from(n));
        Offer { op: Some("ping".into()), fields, caller: None, body: br#"{"ok":true}"#.to_vec(), request_bytes: 0, write: false, waits: false, deferred: false, joined: false, verb: None, io: None }
    }

    fn full_day() -> Value {
        serde_json::json!({DAY_BYTES_KEY: 1 << 20, FULL_DAY_KEY: true})
    }


    fn absent(p: &Path) -> bool {
        !p.exists()
    }

    #[test]
    fn settings_that_do_not_read_record_nothing_and_create_nothing() {
        // Gen5 fails closed where gen3 falls back to the shipped default (divergence frontrecord-unread-settings-record-nothing).
        for (tag, text) in [("unparsed", "{not json".to_owned()), ("refused", serde_json::json!({DAY_BYTES_KEY: "lots"}).to_string())] {
            let rig = rig(tag, Value::Null);
            fs::write(rig.dir.join(SETTINGS_FILE), &text).unwrap();
            let rec = rig.recorder(Duration::from_millis(30));
            assert!(!rec.on() && !rec.offer(ping(0)), "{tag}: recording is off");
            rec.start().unwrap();
            std::thread::sleep(Duration::from_millis(80));
            assert!(!rec.on() && !rec.offer(ping(1)), "{tag}: still off after the writer read its settings again");
            rec.close();
            let paths = rig.paths();
            assert!(absent(&paths.folder) && absent(paths.receipt.as_ref().unwrap()), "{tag}: no recorder output");
        }
    }

    #[test]
    fn a_recorder_switched_off_creates_no_output() {
        let rig = rig("offquiet", serde_json::json!({DAY_BYTES_KEY: 0, FULL_DAY_KEY: true}));
        let rec = rig.recorder(Duration::from_millis(30));
        rec.start().unwrap();
        std::thread::sleep(Duration::from_millis(80));
        rec.close();
        let paths = rig.paths();
        assert!(absent(&paths.folder) && absent(paths.receipt.as_ref().unwrap()), "no folder, no hour file, no receipt");
    }

    #[test]
    fn the_canary_counts_only_call_records_and_a_dropped_call_or_a_writer_failure_is_an_error() {
        let rig = rig("canaryerr", full_day());
        let now = 1_800_000_000.0;
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        w.canary(now);
        w.write(now, vec![("op", PyJson::str("ping")), ("write", PyJson::Bool(false))]);
        w.write(now, vec![("gap", PyJson::int(3)), ("why", PyJson::str("the queue was full"))]);
        w.canary(now + 5.0);
        let doc = rig.receipt();
        assert_eq!(doc["calls"], 1, "a gap line is no call: {doc}");
        w.shared.bump("dropped_queue", 3);
        w.canary(now + 10.0);
        let doc = rig.receipt();
        assert_eq!((doc["errors_total"].as_u64(), doc["calls"].as_u64()), (Some(3), Some(0)), "each dropped call is an error, and restarts the window: {doc}");
        w.shared.bump("writer_errors", 1);
        w.canary(now + 15.0);
        assert_eq!(rig.receipt()["errors_total"], 4, "a writer failure is an error");
    }

    /// frontrecord.py _canary: `held.get("v") != CANARY_VERSION`, Python's equality, so 2.0 is the version.
    #[test]
    fn a_receipt_whose_version_is_a_float_two_is_continued() {
        let rig = rig("canaryfloat", full_day());
        let now = 1_800_000_000.0;
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        w.canary(now);
        let mut held = rig.receipt();
        held["v"] = serde_json::json!(2.0);
        held["calls"] = Value::from(40);
        fs::write(rig.dir.join("_global").join(CANARY_RECEIPT), held.to_string()).unwrap();
        w.canary(now + 1.0);
        assert_eq!(rig.receipt()["calls"].as_u64(), Some(40), "{}", rig.receipt());
    }

    #[test]
    fn a_receipt_another_producer_wrote_is_not_continued() {
        let rig = rig("producer", full_day());
        let receipt = rig.dir.join("_global").join(CANARY_RECEIPT);
        fs::create_dir_all(receipt.parent().unwrap()).unwrap();
        let theirs = serde_json::json!({"v": 2, "enabled_s": CANARY_S, "calls": 50000, "errors_total": 0, "window_start": 1.0, "at": 2.0});
        fs::write(&receipt, theirs.to_string()).unwrap();
        let now = 1_800_000_000.0;
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        w.canary(now);
        let doc = rig.receipt();
        assert_eq!((doc["calls"].as_u64(), doc["enabled_s"].as_f64(), doc["window_start"].as_f64()), (Some(0), Some(0.0), Some(now)), "{doc}");
        assert!(doc["verdict"].as_str().unwrap().starts_with("pending"), "{doc}");
        // Its own window it carries on, across a restart.
        w.write(now, vec![("op", PyJson::str("ping")), ("write", PyJson::Bool(false))]);
        let mut again = Writer::new(Arc::clone(&w.shared), Knobs::read(&rig.paths().settings));
        again.canary(now + 5.0);
        assert_eq!(rig.receipt()["window_start"].as_f64(), Some(now));
    }


    fn on_disk(dir: &Path) -> u64 {
        fs::read_dir(dir).map(|d| d.filter_map(|e| e.ok()).filter(|e| e.file_name() != PRODUCER_MARK).map(|e| e.metadata().unwrap().len()).sum()).unwrap_or(0)
    }

    #[test]
    // The cap budgets the hour journals and their pack sidecars; the producer mark beside them is outside it
    // (divergence frontrecord-cap-holds-hour-files-and-sidecars), so on_disk leaves it out.
    fn every_hour_file_and_pack_sidecar_is_held_under_the_cap() {
        let rig = rig("capdisk", serde_json::json!({DAY_BYTES_KEY: 3000, FULL_DAY_KEY: true}));
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let at = 1_800_000_000.0;
        for n in 0..100 {
            w.write(at, vec![("op", PyJson::str("ping")), ("n", PyJson::int(n))]);
        }
        // The next hour: the old one goes, and the new hour's header and pack index count too.
        for n in 0..100 {
            w.write(at + 3600.0, vec![("op", PyJson::str("ping")), ("n", PyJson::int(n))]);
        }
        assert!(w.shared.count("dropped_cap") > 0, "the cap was reached");
        let disk = on_disk(&rig.paths().folder);
        assert!(disk <= 3000, "the folder holds {disk} bytes past its 3000-byte cap");
    }

    #[test]
    fn an_impossible_opening_keeps_the_existing_history() {
        let rig = rig("caphistory", full_day());
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let at = 1_800_000_000.0;
        w.write(at, vec![("op", PyJson::str("ping"))]);
        let folder = rig.paths().folder;
        let old = folder.join(format!("{}.jsonl", hour_of(at)));
        let bytes = fs::read(&old).unwrap();
        // The next row alone fits, but its header and pack index cannot also fit.
        w.knobs.cap = 1024;
        w.write(at + 3600.0, vec![("op", PyJson::Str("x".repeat(960)))]);
        assert_eq!(w.shared.count("dropped_cap"), 1);
        assert_eq!(fs::read(old).unwrap(), bytes);
        assert_eq!(w.shared.count("hours_deleted"), 0);
    }

    #[test]
    fn opening_and_appending_charge_only_the_bytes_on_disk() {
        let rig = rig("capledger", full_day());
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let at = 1_800_000_000.0;
        let folder = rig.paths().folder;
        for at in [at, at + 1.0, at + 3600.0, at + 2.0] {
            w.write(at, vec![("op", PyJson::str("ping"))]);
            // Also revisit an existing hour: replacing its pack index does not add a second index's bytes.
            assert_eq!(w.total(), on_disk(&folder));
        }
        assert_eq!(w.shared.count("written"), 4);
    }

    #[test]
    fn trim_charges_a_surviving_sidecar_and_does_not_keep_the_removed_hour_open() {
        let rig = rig("capunlink", full_day());
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let at = 1_800_000_000.0;
        w.write(at, vec![("op", PyJson::str("ping"))]);
        let folder = rig.paths().folder;
        let hour = hour_of(at);
        let old = folder.join(format!("{hour}.jsonl"));
        // An in-tree directory makes remove_file fail even under root; the JSONL and index still unlink.
        let stuck = folder.join(format!("{hour}.pack.log"));
        fs::create_dir(&stuck).unwrap();
        fs::write(stuck.join("held"), b"still present").unwrap();
        w.scan();
        let cap = w.knobs.cap;
        w.trim(&hour_of(at + 3600.0), cap);
        assert!(!old.exists());
        let surviving = on_disk(&folder);
        assert!(surviving > 0);
        assert_eq!(w.total(), surviving, "a failed unlink did not make space");
        assert_eq!(w.shared.count("hours_deleted"), 0);
        let mut restarted = Writer::new(Arc::clone(&w.shared), Knobs::read(&rig.paths().settings));
        restarted.scan();
        assert_eq!(restarted.total(), surviving, "a surviving sidecar still counts after a restart");
        // If a delayed call is still in the removed hour, it must reach a visible file, not the unlinked handle.
        w.write(at + 1.0, vec![("op", PyJson::str("ping"))]);
        assert_eq!(last_seq(&old), Some(2));
        assert_eq!(w.total(), on_disk(&folder));
    }

    #[test]
    fn a_partial_row_still_counts_against_the_cap() {
        const CHILD: &str = "GEN5_RECORDER_PARTIAL_ROW_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Limit only the child, not the parallel test harness; surface EFBIG instead of SIGXFSZ.
            // Pipe its report so the limit applies to the journal, not an inherited Fab log file.
            let output = std::process::Command::new("bash")
                .args(["-ec", "trap '' XFSZ; ulimit -f 1; exec \"$@\"", "recorder-limit"])
                .arg(std::env::current_exe().unwrap())
                .args(["--exact", "recorder::tests::a_partial_row_still_counts_against_the_cap"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(output.status.success() && stdout.contains("1 passed"), "{}\n{stdout}\n{}", output.status, String::from_utf8_lossy(&output.stderr));
            return;
        }
        let rig = rig("partialrow", full_day());
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let at = 1_800_000_000.0;
        w.write(at, vec![("op", PyJson::str("ping"))]);
        let folder = rig.paths().folder;
        let journal = folder.join(format!("{}.jsonl", hour_of(at)));
        assert!(fs::metadata(&journal).unwrap().len() < 1024);
        w.write(at + 1.0, vec![("op", PyJson::Str("x".repeat(2048)))]);
        assert_eq!(fs::metadata(&journal).unwrap().len(), 1024, "the kernel wrote a prefix");
        assert_eq!(w.total(), on_disk(&folder));
        assert_eq!(w.shared.count("writer_errors"), 1);
        assert_eq!(w.shared.count("written"), 1);
        assert_eq!(last_seq(&journal), Some(1));
        assert!(w.file.is_none(), "never append another row to the incomplete line");
    }

    #[test]
    fn an_hour_whose_first_line_cannot_fit_creates_no_file() {
        let rig = rig("capnone", serde_json::json!({DAY_BYTES_KEY: 50, FULL_DAY_KEY: true}));
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        w.write(1_800_000_000.0, vec![("op", PyJson::str("ping"))]);
        assert_eq!(w.shared.count("dropped_cap"), 1);
        assert_eq!(on_disk(&rig.paths().folder), 0, "no header, hour file or pack index for a line that is dropped");
    }

    #[test]
    fn time_the_recorder_was_off_never_counts_as_enabled() {
        let rig = rig("offtime", full_day());
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let now = 1_800_000_000.0;
        w.tick(now);
        fs::write(rig.dir.join(SETTINGS_FILE), serde_json::json!({DAY_BYTES_KEY: 0, FULL_DAY_KEY: true}).to_string()).unwrap();
        w.tick(now + 5.0);
        fs::write(rig.dir.join(SETTINGS_FILE), full_day().to_string()).unwrap();
        w.tick(now + 8.0);
        let doc = rig.receipt();
        assert_eq!(doc["enabled_s"].as_f64(), Some(0.0), "the 8 s since the last on-tick were off: {doc}");
        w.tick(now + 13.0);
        assert_eq!(rig.receipt()["enabled_s"].as_f64(), Some(5.0), "on again, its own ticks count");
    }

    #[test]
    fn a_dropped_call_is_a_gap_line_and_a_count() {
        let rig = rig("gap", serde_json::json!({DAY_BYTES_KEY: 64 << 20, FULL_DAY_KEY: true}));
        let rec = rig.recorder(Duration::from_secs(5));
        // The writer not yet running: the queue fills at QUEUE_MAX, and each call past it is dropped and counted.
        for n in 0..QUEUE_MAX {
            assert!(rec.offer(ping(n)));
        }
        assert!(!rec.offer(ping(QUEUE_MAX)) && !rec.offer(ping(QUEUE_MAX + 1)));
        rec.start().unwrap();
        assert!(rec.flush(Duration::from_secs(20)));
        rec.close();
        let lines = rig.lines();
        let gaps: Vec<&Value> = lines.iter().filter(|l| l.get("gap").is_some()).collect();
        assert_eq!(gaps.len(), 1, "one gap line where the calls were dropped");
        assert_eq!((gaps[0]["gap"].as_u64(), gaps[0]["why"].as_str()), (Some(2), Some("the queue was full")));
        assert!(gaps[0]["seq"].is_u64(), "{}", gaps[0]);
        let records = lines.iter().filter(|l| l["op"] == "ping").count();
        assert_eq!(records, QUEUE_MAX);
        assert_eq!(rec.counts().get("dropped_queue"), Some(&2));
        assert_eq!(rec.counts().get("written"), Some(&(QUEUE_MAX as u64 + 1)));
    }

    #[test]
    fn a_cap_of_zero_records_nothing_and_is_read_live() {
        let rig = rig("cap0", serde_json::json!({DAY_BYTES_KEY: 0, FULL_DAY_KEY: true}));
        let rec = rig.recorder(Duration::from_millis(50));
        assert!(!rec.on() && !rec.offer(ping(0)));
        rec.start().unwrap();
        fs::write(rig.dir.join(SETTINGS_FILE), full_day().to_string()).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !rec.on() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(rec.offer(ping(1)));
        assert!(rec.flush(Duration::from_secs(5)));
        fs::write(rig.dir.join(SETTINGS_FILE), serde_json::json!({DAY_BYTES_KEY: 0, FULL_DAY_KEY: true}).to_string()).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while rec.on() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(!rec.offer(ping(2)));
        rec.close();
        let ops: Vec<Value> = rig.lines().into_iter().filter(|l| l.get("seq").is_some()).map(|l| l["op"].clone()).collect();
        assert_eq!(ops, vec![Value::from("ping")]);
    }

    #[test]
    fn the_canary_cap_holds_until_the_full_day_is_on() {
        let rig = rig("capday", serde_json::json!({DAY_BYTES_KEY: 1 << 20, CANARY_BYTES_KEY: 4096}));
        assert_eq!(Knobs::read(&rig.paths().settings).cap, 4096);
        fs::write(rig.dir.join(SETTINGS_FILE), full_day().to_string()).unwrap();
        assert_eq!(Knobs::read(&rig.paths().settings).cap, 1 << 20);
        // Gen3's shipped defaults: the canary's 8 MiB until the full day is on.
        fs::write(rig.dir.join(SETTINGS_FILE), "{}").unwrap();
        assert_eq!(Knobs::read(&rig.paths().settings).cap, 8388608);
    }

    #[test]
    fn the_canary_passes_only_on_enabled_hours_and_observed_calls_and_restarts_at_an_error() {
        let rig = rig("canary", serde_json::json!({CANARY_CALLS_KEY: 50}));
        let now = 1_800_000_000.0;
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        w.canary(now);
        let doc = rig.receipt();
        assert_eq!((doc["calls"].as_u64(), doc["enabled_s"].as_f64(), doc["window_start"].as_f64()), (Some(0), Some(0.0), Some(now)));
        // Enabled hours from earlier runs, carried by the receipt; this run adds its own ticks and calls.
        let mut held = doc.clone();
        held["enabled_s"] = Value::from(CANARY_S - 5.0);
        held["calls"] = Value::from(40);
        fs::write(rig.dir.join("_global").join(CANARY_RECEIPT), held.to_string()).unwrap();
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        w.canary(now + 1.0);
        w.shared.bump("written_calls", 9);
        w.canary(now + 6.0);
        assert!(rig.receipt()["verdict"].as_str().unwrap().starts_with("pending"), "49 of 50 calls");
        w.shared.bump("written_calls", 1);
        w.canary(now + 7.0);
        let doc = rig.receipt();
        assert!(doc["verdict"].as_str().unwrap().starts_with("pass"), "{doc}");
        w.shared.offer_errors.fetch_add(1, Ordering::Relaxed);
        w.canary(now + 8.0);
        let doc = rig.receipt();
        assert!(doc["verdict"].as_str().unwrap().starts_with("pending"), "{doc}");
        assert_eq!((doc["errors_total"].as_u64(), doc["calls"].as_u64(), doc["enabled_s"].as_f64()), (Some(1), Some(0), Some(0.0)));
        // An older receipt's shape is not read as evidence.
        fs::write(rig.dir.join("_global").join(CANARY_RECEIPT), r#"{"verdict": "pass: old", "since": 0}"#).unwrap();
        Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings)).canary(now + 9.0);
        assert!(rig.receipt()["verdict"].as_str().unwrap().starts_with("pending"));
        // A stopped recorder restarted a day later with no calls adds at most two ticks, never the wall time between.
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        w.canary(now + 9.0 + CANARY_S + 3600.0);
        w.canary(now + 9.0 + CANARY_S + 3605.0);
        let doc = rig.receipt();
        assert!(doc["enabled_s"].as_f64().unwrap() < 60.0 && doc["calls"] == 0, "{doc}");
    }

    #[test]
    fn past_the_cap_the_oldest_hour_goes_first() {
        let rig = rig("trim", serde_json::json!({DAY_BYTES_KEY: 1000000, FULL_DAY_KEY: true}));
        fs::DirBuilder::new().mode(0o700).create(rig.dir.join("rec")).unwrap();
        let old: Vec<String> = [0.0, 3600.0].iter().map(|t| hour_of(*t) + ".jsonl").collect();
        for name in &old {
            fs::write(rig.dir.join("rec").join(name), [br#"{"seq":1}"#.as_slice(), b"\n", &vec![b' '; 497000], b"\n"].concat()).unwrap();
        }
        let rec = rig.recorder(SETTINGS_S);
        rec.start().unwrap();
        for n in 0..400 {
            let mut call = ping(n);
            call.body = serde_json::to_vec(&serde_json::json!({"ok": true, "data": {"pad": "x".repeat(500)}})).unwrap();
            rec.offer(call);
        }
        assert!(rec.flush(Duration::from_secs(10)));
        rec.close();
        assert!(!rig.dir.join("rec").join(&old[0]).exists());
        assert_eq!(rec.counts().get("hours_deleted"), Some(&1));
        let total: u64 = fs::read_dir(rig.dir.join("rec")).unwrap().filter_map(|e| e.ok()).filter(|e| e.file_name().to_string_lossy().ends_with(".jsonl")).map(|e| e.metadata().unwrap().len()).sum();
        assert!(total <= 1000000, "{total}");
        // An old hour whose last 64 KiB hold no record carries no seq on (gen3 _last_seq reads that tail only).
        assert_eq!(rig.lines().iter().filter_map(|l| l["seq"].as_u64()).max(), Some(400));
    }

    #[test]
    fn a_credential_is_recorded_as_its_op_and_reason_only() {
        let empty = Map::new();
        let answer = serde_json::json!({"ok": true});
        assert_eq!(redaction(Some("identity.add"), &empty, &answer).as_deref(), Some("enrolls a key"));
        assert!(redaction(Some("tool.vault_read"), &empty, &answer).is_some());
        assert!(redaction(None, &empty, &answer).is_some());
        let with = |name: &str, value: Value| {
            let mut m = Map::new();
            m.insert(name.into(), value);
            m
        };
        assert!(redaction(Some("cli.run"), &with("words", serde_json::json!(["secret", "get"])), &answer).is_some());
        assert!(redaction(Some("settings.get"), &with("key", Value::from("proxy.api_key")), &answer).is_some());
        assert!(redaction(Some("chat.post"), &with("authorization", Value::from("x")), &answer).is_some());
        assert!(redaction(Some("chat.post"), &with("author", Value::from("x")), &answer).is_none());
        assert!(redaction(Some("chat.post"), &with("authenticated", Value::from("x")), &answer).is_none());
        let planted = format!("sk-planted{}", "Q".repeat(24));
        assert!(redaction(Some("chat.post"), &with("text", Value::from(planted)), &answer).is_some());
        assert!(redaction(Some("chat.rows"), &empty, &serde_json::json!({"ok": true, "data": {"seed_hex": "00"}})).is_some());
        assert!(redaction(Some("chat.rows"), &with("room", Value::from("r")), &answer).is_none());
    }

    /// `chat.wait`'s `token` member is the wake plane's cursor (gen3 chatread/wake.py `Plane.token`, "instance:gen"),
    /// never a credential: on gen3 SECRET_NAME matched it and every one of the 03Z hour's 700 chat.wait records was
    /// recorded as op-and-reason only, invisible to handler-deadline accounting (lane/gen5-d19-abandoned-withdraw-1205).
    #[test]
    fn a_chat_wait_token_is_not_a_credential() {
        let empty = Map::new();
        let answer = serde_json::json!({"ok": true});
        let mut token = Map::new();
        token.insert("token".into(), Value::from("ab12:7"));
        assert_eq!(redaction(Some("chat.wait"), &token, &answer), None);
        assert_eq!(
            redaction(Some("chat.wait"), &empty, &serde_json::json!({"ok": true, "data": {"token": "ab12:7", "ring": "r1"}})),
            None
        );
        // The exemption is the op's own member, not the name anywhere: another op's token still redacts.
        assert!(redaction(Some("chat.post"), &token, &answer).is_some());
        let rung_token = format!("sk-rung{}", "x".repeat(24));
        assert!(redaction(Some("chat.rung"), &empty, &serde_json::json!({"ok": true, "data": {"token": rung_token}})).is_some());
    }

    #[test]
    fn normalize_reads_the_clock_and_the_home_out() {
        let v = serde_json::json!({"ts": 5, "text": "at 2026-12-03T10:11:12.5Z and 10:11Z in /h/x", "n": [1, "/h"]});
        assert_eq!(normalize(&v, "/h"), serde_json::json!({"ts": "<ts>", "text": "at <time> and <clock> in <home>/x", "n": [1, "<home>"]}));
        assert_eq!(hour_of(0.0), "19700101T00");
        assert_eq!(hour_of(1_800_000_000.0), "20270115T08");
        assert!(is_hour("20270115T08.jsonl") && !is_hour("20270115T08.pack.json"));
    }
}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn redaction_fails_closed_when_nesting_exceeds_depth_limit() {
        let planted = format!("sk-planted{}", "Q".repeat(24));
        let mut deep = serde_json::json!({"api_key": planted});
        for _ in 0..70 {
            deep = Value::Array(vec![deep]);
        }
        let empty = Map::new();
        assert!(
            redaction(Some("chat.rows"), &empty, &deep).is_some(),
            "deeply nested answer beyond inspection depth must fail closed (redact)"
        );
        let mut fields = Map::new();
        fields.insert("payload".into(), deep);
        assert!(
            redaction(Some("chat.post"), &fields, &serde_json::json!({"ok": true})).is_some(),
            "deeply nested request beyond inspection depth must fail closed (redact)"
        );
    }

    #[test]
    fn offer_rejects_overflowing_request_bytes_without_panic() {
        let dir = std::env::temp_dir().join(format!("g5recoflw-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new().mode(0o700).recursive(true).create(&dir).unwrap();
        fs::write(
            dir.join(SETTINGS_FILE),
            serde_json::json!({DAY_BYTES_KEY: 1 << 20, FULL_DAY_KEY: true}).to_string(),
        )
        .unwrap();
        let paths = Paths {
            folder: dir.join("rec"),
            receipt: None,
            settings: dir.join(SETTINGS_FILE),
            home: dir.to_string_lossy().into_owned(),
            state_root: dir.to_string_lossy().into_owned(),
        };
        let rec = Recorder::new(paths, SETTINGS_S);
        let accepted = rec.offer(Offer {
            op: Some("ping".into()),
            fields: Map::new(),
            caller: None,
            body: br#"{"ok":true}"#.to_vec(),
            request_bytes: usize::MAX,
            write: false,
            waits: false,
            deferred: false,
            joined: false,
            verb: None,
            io: None,
        });
        assert!(!accepted, "overflowing request_bytes must be dropped, never panic or wrap");
        assert_eq!(rec.counts().get("dropped_queue"), Some(&1));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn joined_and_verb_are_recorded_when_present_and_omitted_otherwise() {
        let dir = std::env::temp_dir().join(format!("g5recjv-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::DirBuilder::new().mode(0o700).recursive(true).create(&dir).unwrap();
        fs::write(
            dir.join(SETTINGS_FILE),
            serde_json::json!({DAY_BYTES_KEY: 1 << 20, FULL_DAY_KEY: true}).to_string(),
        )
        .unwrap();
        let paths = Paths {
            folder: dir.join("rec"),
            receipt: None,
            settings: dir.join(SETTINGS_FILE),
            home: dir.to_string_lossy().into_owned(),
            state_root: dir.to_string_lossy().into_owned(),
        };
        let rec = Recorder::new(paths, Duration::from_millis(50));
        let mut writer = Writer::new(Arc::clone(&rec.shared), Knobs::read(&rec.shared.paths.settings));
        let mut fields = Map::new();
        fields.insert("op".into(), Value::from("cli.run"));
        fields.insert("words".into(), serde_json::json!(["gate", "--repo", "/tmp/r"]));
        let first = writer.record(Offer {
            op: Some("cli.run".into()),
            fields: fields.clone(),
            caller: None,
            body: br#"{"error":"handler_deadline","ok":false}"#.to_vec(),
            request_bytes: 64,
            write: true,
            waits: false,
            deferred: false,
            joined: false,
            verb: Some("gate".into()),
            io: None,
        });
        assert!(first.iter().any(|(k, v)| *k == "verb" && matches!(v, PyJson::Str(s) if s == "gate")));
        assert!(!first.iter().any(|(k, _)| *k == "joined"), "initial try must omit joined");

        let joined = writer.record(Offer {
            op: Some("cli.run".into()),
            fields,
            caller: None,
            body: br#"{"error":"handler_deadline","ok":false}"#.to_vec(),
            request_bytes: 64,
            write: true,
            waits: false,
            deferred: false,
            joined: true,
            verb: Some("gate".into()),
            io: None,
        });
        assert!(joined.iter().any(|(k, v)| *k == "joined" && matches!(v, PyJson::Bool(true))));
        assert!(joined.iter().any(|(k, v)| *k == "verb" && matches!(v, PyJson::Str(s) if s == "gate")));
        writer.write(1_797_183_000.0, joined);
        let _ = fs::remove_dir_all(&dir);
    }
}
