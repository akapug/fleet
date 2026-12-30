//! WHO PASSES AND WHO IS REFUSED: beside the hour files the writer keeps one small table (fleetd-release release_follow_callers.rs),
//! a row for each form of call and unit of caller with how often it passed and was refused under which version. The release
//! follower reads it while a version is on trial; it never reads an hour file. A line says `refused` where the answer turns its caller away, and
//! `rc` where a command ended with another code than 0.
//!
//! NEVER IN THE WAY: `offer` runs after the answer left (one lock, two bounds, a push); hashing, redaction and the disk are the
//! writer thread's. Every SETTINGS_S the writer reads its settings again. The cap is
//! `fleetd.front_record_day_bytes`; past it the oldest hour goes first, and an hour that alone passes it stops being written
//! until the next. A cap of 0 records nothing (the rollback).

use crate::settings::{until_view, SETTINGS_FILE};
use fleetd_infra::crypto::sha256_hex;
use fleetd_infra::fs::{open_no_follow, read_no_follow, read_regular, replace_unsynced, ReplaceOptions};
use fleetd_infra::pyjson::{dumps, dumps_spaced, PyJson};
use fleetd_infra::regex::{python, Regex};
use fleetd_infra::time::{civil_from_days, now_epoch as now};
use fleetd_release::release_follow_callers::Callers;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub const DAY_BYTES_KEY: &str = "fleetd.front_record_day_bytes";
pub const ALLOW_KEY: &str = "fleetd.front_record_allow";
/// The record shape a replay reads.
pub const VERSION: u64 = 1;
/// Calls held for the writer before a new one is dropped and counted, and the bytes they may hold.
pub const QUEUE_MAX: usize = 4096;
pub const QUEUE_BYTES: usize = 64 << 20;
/// How often the writer reads its settings again.
pub const SETTINGS_S: Duration = Duration::from_secs(5);
/// The journal's folder under the fleet global dir.
pub const FOLDER: &str = ".state/frontrecord";
/// What a record says of the files its call wrote (the declared divergence above).
const TOUCHED_WHY: &str = "fleet duties do not report per-call file writes: the files this call wrote are unmeasured";
const PACK_NONE: &str = "fleetd-front does not ship a state packer in fleet 0.1";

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
const STRIP: &str = "sig";
const NORMAL_KEYS: [&str; 9] = ["ts", "at", "sig", "sign_hex", "server_time_ms", "instance_id", "pid", "age_s", "pane"];
const VERB_MEMBERS: [&str; 3] = ["verb", "words", "args"];
const VERB_WORDS: usize = 3;
const KEY_MEMBERS: [&str; 2] = ["key", "keys"];
/// Flag names, and other words' kinds, a record keeps of one command call.
const SHAPE_MAX: usize = 24;
/// The table of callers is written at most once in this many settings periods.
const CALLERS_EVERY: u32 = 6;
/// Refusals that judge no request: the front had no time, no room or no sure identity for it, and the same call passes later.
const NOT_JUDGED: [&str; 11] = [
    "handler_deadline", "hook_deadline", "hook_unavailable", "work_saturated", "too_many_waits", "page_expired", "authority_lost",
    "authority_unconfirmed", "identity_snapshot_stale", "identity_snapshot_unconfirmed", "STORE_CLOSED",
];

struct Patterns {
    op: Regex,
    name: Regex,
    value: Regex,
    time_iso: Regex,
    clock: Regex,
    uuid: Regex,
    flag: Regex,
    number: Regex,
    id: Regex,
    event: Regex,
    tool: Regex,
    unit: Regex,
}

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
            uuid: re(r"[0-9a-fA-F]{8}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{4}-[0-9a-fA-F]{12}"),
            flag: re(r"^--[a-z][a-z0-9-]{0,40}$"),
            number: re(r"^[+-]?\d+(\.\d+)?$"),
            id: re(r"^([A-Za-z][A-Za-z_-]*[/#_-]\d+|[A-Za-z]+[_-][0-9a-f]{8,})$"),
            // Some harnesses name themselves before the event (`devin:PreToolUse`), some begin it small.
            event: re(r"^([a-z]{2,12}:)?[A-Za-z]{3,31}$"),
            tool: re(r"^([A-Z][A-Za-z]{1,31}|[a-z][a-z_]{1,31}|mcp__[A-Za-z0-9_-]{1,59})$"),
            unit: re(r"^[A-Za-z0-9@._:\\-]{1,128}$"),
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

/// Whether a word's text is shaped like a credential (a private key, an API token, a JWT): the same
/// value pattern the recorder redacts by. A caller that must not send a typed secret on (the refusal
/// notice naming a refused command) asks this instead of keeping its own list.
pub fn looks_like_secret(text: &str) -> bool {
    !text.is_empty() && patterns().value.is_match(text)
}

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

pub fn redaction(op: Option<&str>, fields: &Map<String, Value>, answer: &Value) -> Option<String> {
    named_redaction(op, fields).or_else(|| value_redaction(op.unwrap_or_default(), fields, answer))
}

/// The same by the op, its verb, a setting's key and the request's own member names: all that a record without values holds.
fn named_redaction(op: Option<&str>, fields: &Map<String, Value>) -> Option<String> {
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
    // The key of `fleet projects account NAME --api-key` and of `fleet room join` comes beside the words, and may stand among them by mistake.
    let words = fields.get("words").and_then(Value::as_array).map_or(&[][..], Vec::as_slice);
    if [["projects", "account"], ["room", "join"]].iter().any(|verb| words.len() >= 2 && words.iter().zip(verb).all(|(w, v)| w == v)) {
        return Some("the call may carry a project's key".into());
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
    if fields.keys().any(|name| secret_name(name) && !(op == "chat.wait" && name == "token")) {
        return Some("a request member named like a credential".into());
    }
    None
}

fn value_redaction(op: &str, fields: &Map<String, Value>, answer: &Value) -> Option<String> {
    let p = patterns();
    let request = Value::Object(fields.clone());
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

/// What a command word is, never what it says.
fn word_kind(word: &str) -> &'static str {
    let p = patterns();
    let hex = word.bytes().all(|b| b.is_ascii_hexdigit()) && word.bytes().any(|b| b.is_ascii_digit());
    if p.number.is_match(word) {
        "number"
    } else if word.len() == 36 && p.uuid.is_match(word) {
        "id"
    } else if hex && (7..=64).contains(&word.len()) {
        "sha"
    } else if p.id.is_match(word) {
        "id"
    } else if word.contains('/') || word.starts_with('~') || word == "." || word == ".." {
        "path"
    } else {
        "word"
    }
}

/// A command call's form: its flag names (before `--`, cut at `=`, sorted, once each) and the kind of every other word, in order.
fn command_shape(words: &[String]) -> PyJson {
    let mut flags = BTreeSet::new();
    let mut kinds = Vec::new();
    let mut positional = false;
    for word in words {
        if !positional && word == "--" {
            positional = true;
        } else if !positional {
            let name = word.split_once('=').map_or(word.as_str(), |(name, _)| name);
            if patterns().flag.is_match(name) && !looks_like_secret(name) {
                flags.insert(name);
                continue;
            }
        }
        if kinds.len() < SHAPE_MAX {
            kinds.push(PyJson::str(word_kind(word)));
        }
    }
    let flags = flags.into_iter().take(SHAPE_MAX).map(PyJson::str).collect();
    PyJson::Object(vec![("flags".to_owned(), PyJson::Array(flags)), ("kinds".to_owned(), PyJson::Array(kinds))])
}

/// Whether a hook event or tool name (including any `__`-delimited MCP segment) is shaped like a credential.
fn hook_looks_like_secret(name: &str) -> bool {
    looks_like_secret(name) || name.split("__").any(looks_like_secret)
}

/// A hook call's event and tool names, each only when it looks like one; nothing else of its payload is read.
fn hook_form(fields: &Map<String, Value>) -> Option<PyJson> {
    let p = patterns();
    let payload = fields.get("payload");
    let member = |name: &str| payload.and_then(|doc| doc.get(name)).and_then(Value::as_str);
    let event = fields.get("event").and_then(Value::as_str).or_else(|| member("hook_event_name"));
    let form: Vec<(String, PyJson)> = [
        ("event", event.filter(|e| p.event.is_match(e) && !hook_looks_like_secret(e))),
        ("tool", member("tool_name").filter(|t| p.tool.is_match(t) && !hook_looks_like_secret(t))),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| (k.to_owned(), PyJson::str(v))))
    .collect();
    (!form.is_empty()).then_some(PyJson::Object(form))
}

/// The service, timer or scope a `/proc/<pid>/cgroup` text puts its process in, the ids and numbers of its name as `N`
/// so one kind of unit is one name.
fn unit_name(cgroup: &str) -> Option<String> {
    let path = cgroup.lines().find_map(|line| line.strip_prefix("0::"))?;
    let unit = path.trim().rsplit('/').find(|part| [".service", ".scope", ".timer"].iter().any(|end| part.ends_with(end)))?;
    if !patterns().unit.is_match(unit) {
        return None;
    }
    let (stem, kind) = unit.rsplit_once('.')?;
    let stem = patterns().uuid.replace_all(stem, "N");
    let is_id = |token: &str| {
        let digits = token.bytes().filter(u8::is_ascii_digit).count();
        // A transient unit's name is a letter before its number (`run-r1f2e`, `run-u12`).
        let tail = token.strip_prefix(['r', 'u', 'i', 'p']).unwrap_or(token);
        let hex = tail.len() >= 4 && tail.bytes().all(|b| b.is_ascii_hexdigit());
        digits > 0 && (digits >= 3 || digits == token.len() || hex || tail.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut out = String::new();
    for piece in stem.split_inclusive(['-', '_', '.', '@', ':', '\\']) {
        let token = piece.trim_end_matches(['-', '_', '.', '@', ':', '\\']);
        out.push_str(if is_id(token) { "N" } else { token });
        out.push_str(&piece[token.len()..]);
    }
    Some(format!("{out}.{kind}"))
}

/// The unit of a caller's process now; "unknown" when it has gone or names none.
fn unit_of(pid: i32) -> String {
    Some(pid)
        .filter(|pid| *pid > 0)
        .and_then(|pid| read_regular(Path::new(&format!("/proc/{pid}/cgroup"))).ok())
        .and_then(|text| unit_name(&String::from_utf8_lossy(&text)))
        .unwrap_or_else(|| "unknown".to_owned())
}

/// The kernel's peer of one connection, and its unit once somebody has read it.
pub struct Sighting {
    pid: i32,
    unit: OnceLock<String>,
}

impl Sighting {
    fn unit(&self) -> &str {
        self.unit.get_or_init(|| unit_of(self.pid))
    }
}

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

fn canonical(value: &Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap_or_default()
}

/// How many bytes [`canonical`] would write.
fn canonical_len(value: &Value) -> usize {
    struct Count(usize);
    impl Write for Count {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 += bytes.len();
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let mut count = Count(0);
    serde_json::to_writer(&mut count, value).map_or(0, |()| count.0)
}

/// An answer's `ok`, the rest passed over unbuilt.
#[derive(serde::Deserialize)]
struct AnswerOk {
    #[serde(default)]
    ok: Option<Value>,
    #[serde(default)]
    error: Option<Value>,
}

/// What a command answers inside an ok answer: its exit code and what it wrote to stderr.
#[derive(serde::Deserialize)]
struct Command {
    data: CommandEnd,
}

#[derive(Default, serde::Deserialize)]
#[serde(default)]
struct CommandEnd {
    rc: i64,
    notes: Vec<String>,
    err: Vec<String>,
}

impl CommandEnd {
    /// A hook's verdict is an answer, never a refusal of the hook.
    fn of(op: &str, body: &[u8]) -> CommandEnd {
        let read = (!matches!(op, "hook" | "hook.policy")).then(|| serde_json::from_slice::<Command>(body).ok()).flatten();
        read.map(|c| c.data).unwrap_or_default()
    }

    /// It turned its caller away: with the exit code of a call it does not take (2), or for a right it names as missing. Any
    /// other end but 0 is what the command found.
    fn refused(&self) -> bool {
        self.rc == 2 || self.rc != 0 && self.notes.iter().chain(&self.err).any(|line| crate::refusal_notice::looks_like_missing_right(line))
    }
}

/// The form of a recorded call in words, from its record alone, so it says no more than the record does. A name no program of
/// ours would send is `?`.
fn form_of(doc: &[(&'static str, PyJson)]) -> String {
    let at = |key: &str| doc.iter().find(|(name, _)| *name == key).map(|(_, value)| value);
    let plain = |word: &str| {
        let fits = word.len() <= 64 && word.bytes().all(|b| b.is_ascii_lowercase() || matches!(b, b'_' | b'.' | b'-'));
        if fits && !looks_like_secret(word) { word.to_owned() } else { "?".to_owned() }
    };
    let mut words: Vec<String> = ["op", "verb"].into_iter().filter_map(|key| at(key)?.as_str().map(plain)).collect();
    if let Some(PyJson::Object(hook)) = at("hook") {
        words.extend(hook.iter().filter_map(|(_, name)| name.as_str().filter(|n| !hook_looks_like_secret(n)).map(str::to_owned)));
    }
    if let Some(PyJson::Object(fields)) = at("fields") {
        let names: BTreeSet<String> = fields.iter().map(|(name, _)| plain(name)).take(SHAPE_MAX).collect();
        words.push(format!("[{}]", names.into_iter().collect::<Vec<_>>().join(" ")));
    }
    if let Some(PyJson::Array(flags)) = at("shape").and_then(|shape| shape.get("flags")) {
        words.extend(flags.iter().filter_map(|flag| flag.as_str().filter(|f| !looks_like_secret(f)).map(str::to_owned)));
    }
    words.join(" ")
}

pub fn hour_of(epoch: f64) -> String {
    let secs = epoch.floor() as i64;
    let (y, m, d) = civil_from_days(secs.div_euclid(86400));
    format!("{y:04}{m:02}{d:02}T{:02}", secs.rem_euclid(86400) / 3600)
}

fn is_hour(name: &str) -> bool {
    let b = name.as_bytes();
    b.len() == 17
        && b[..8].iter().all(u8::is_ascii_digit)
        && b[8] == b'T'
        && b[9..11].iter().all(u8::is_ascii_digit)
        && &b[11..] == b".jsonl"
}

fn anchor(home: &str, state_root: &str) -> String {
    if home != state_root && home.starts_with(&format!("{state_root}/")) {
        state_root.to_owned()
    } else {
        home.to_owned()
    }
}

fn round_to(x: f64, places: i32) -> f64 {
    let scale = 10f64.powi(places);
    (x * scale).round() / scale
}

fn catalog_entry(key: &str) -> Option<&'static Value> {
    fleetd_infra::json::compiled_in(fleetd_store::settings::catalog::shipped_fleet_json()).get("keys")?.get(key)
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
}

impl Knobs {
    /// The recorder's settings, failing CLOSED: an override file that exists and does not read as a JSON object, or a recorder key whose override the catalog's law refuses, is a cap of 0, so nothing is recorded until they read again.
    fn read(file: &Path) -> Knobs {
        let off = Knobs { cap: 0, allow: HashSet::new() };
        let stored = match read_regular(file) {
            Ok(bytes) => match serde_json::from_slice::<Value>(&bytes) {
                Ok(Value::Object(map)) => until_view(&map, now()),
                _ => return off,
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
            Err(_) => return off,
        };
        let read = || -> Option<Knobs> {
            let cap = setting(&stored, DAY_BYTES_KEY)?.as_u64()?;
            let allow = setting(&stored, ALLOW_KEY)?.as_array()?.iter().map(|s| s.as_str().map(str::to_owned)).collect::<Option<_>>()?;
            Some(Knobs { cap, allow })
        };
        read().unwrap_or(off)
    }
}

/// Where a recorder writes and what it reads.
pub struct Paths {
    pub folder: PathBuf,
    pub settings: PathBuf,
    pub home: String,
    pub state_root: String,
}

impl Paths {
    pub fn for_front(global: &Path, state_root: &Path) -> Paths {
        let (fleet_global, home) = match crate::listen::home_from_global(global) {
            Some(home) => (home.join("_global"), home.to_path_buf()),
            None => (global.to_path_buf(), global.to_path_buf()),
        };
        Paths {
            folder: fleet_global.join(FOLDER),
            settings: global.join(SETTINGS_FILE),
            home: home.to_string_lossy().into_owned(),
            state_root: state_root.to_string_lossy().into_owned(),
        }
    }
}

/// `rchar` counts bytes the CALLING THREAD got back from read(2), page-cache hits included; `wchar` counts
/// bytes written. `syscalls` is syscr + syscw.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CallIo {
    pub rchar: u64,
    pub wchar: u64,
    pub syscalls: u64,
    /// Whether both snapshots existed. A zero delta is a real reading; an absent snapshot is not, and the writer
    /// leaves the fields out rather than writing a zero that would mean "read nothing" when it means "unmeasured".
    pub filled: bool,
}

/// One reading of the calling thread's own counters (`/proc/thread-self/io`: rchar, wchar, syscr, syscw).
pub fn call_io_snapshot() -> Option<CallIo> {
    thread_io().map(|(io, _)| io)
}

/// The kernel charges the snapshot read itself after formatting its counters. Start the body
/// past those bytes so even a duty doing no I/O measures zero. Leave the journal's baseline alone.
pub(crate) fn body_io_start() -> Option<CallIo> {
    let (mut io, bytes) = thread_io()?;
    io.rchar = io.rchar.checked_add(bytes)?;
    Some(io)
}

fn thread_io() -> Option<(CallIo, u64)> {
    // fail-open-allow: a counter that does not read is left out of the record, never a zero; /proc/thread-self is a link, which the checked reader does not follow
    let text = std::fs::read_to_string("/proc/thread-self/io").ok()?;
    let mut rchar = None;
    let mut wchar = None;
    let mut reads = None;
    let mut writes = None;
    for line in text.lines() {
        let (key, value) = line.split_once(':')?;
        match key.trim() {
            "rchar" => rchar = value.trim().parse::<u64>().ok(),
            "wchar" => wchar = value.trim().parse::<u64>().ok(),
            "syscr" => reads = value.trim().parse::<u64>().ok(),
            "syscw" => writes = value.trim().parse::<u64>().ok(),
            _ => {}
        }
    }
    let io = CallIo {
        rchar: rchar?,
        wchar: wchar?,
        syscalls: reads?.saturating_add(writes?),
        filled: true,
    };
    Some((io, text.len() as u64))
}

/// `after` minus `before`, never below zero: the counters are monotonic, but a thread that died and had its tid
/// reused between the two reads would otherwise hand back a negative. A missing reading is a zero delta, which the
/// writer then leaves out of the record rather than reporting as "read nothing".
impl CallIo {
    pub fn delta(before: Option<CallIo>, after: Option<CallIo>) -> CallIo {
        match (before, after) {
            (Some(a), Some(b)) => CallIo {
                rchar: b.rchar.saturating_sub(a.rchar),
                wchar: b.wchar.saturating_sub(a.wchar),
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
    /// What [`Recorder::sight`] gave for this connection; None for a caller of another uid.
    pub from: Option<Arc<Sighting>>,
    /// The answer's bytes as they were written.
    pub body: Vec<u8>,
    pub request_bytes: usize,
    pub write: bool,
    pub waits: bool,
    pub deferred: bool,
    /// The try joined an attempt already running or finished in the front's attempts memo (never started a second run).
    pub joined: bool,
    pub no_key: bool,
    /// The routed CLI verb (`words[0]`) for a `cli.run` call whose verb matched a registered duty.
    pub verb: Option<String>,
    pub io: Option<CallIo>,
}

#[derive(Default)]
struct Queue {
    items: VecDeque<(f64, Offer)>,
    /// Callers whose unit is to be read, before any queued line.
    seen: Vec<Arc<Sighting>>,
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
    counts: Mutex<BTreeMap<String, u64>>,
    hour_files: AtomicUsize,
    allow_len: AtomicUsize,
    cap_bytes: AtomicU64,
}

impl Shared {
    fn bump(&self, name: &str, by: u64) {
        *self.counts.lock().unwrap_or_else(|e| e.into_inner()).entry(name.to_owned()).or_default() += by;
    }

    #[cfg(test)]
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

    /// Have the writer read the unit of a caller that is still waiting for its answer: after its answer, what a
    /// deferred hook call settles can outlast the caller's process. One lock and a push; never a read here.
    pub fn sight(&self, pid: i32) -> Arc<Sighting> {
        let sighting = Arc::new(Sighting { pid, unit: OnceLock::new() });
        if let Ok(mut q) = self.shared.queue.lock() {
            if !q.closed && q.seen.len() < QUEUE_MAX {
                q.seen.push(Arc::clone(&sighting));
                self.shared.ready.notify_one();
            }
        }
        sighting
    }

    /// Queue one answered call. Never blocks past one lock; true when queued. Past QUEUE_MAX calls or QUEUE_BYTES the
    /// call is dropped and counted, and the writer puts a gap line where it was.
    pub fn offer(&self, offer: Offer) -> bool {
        if !self.on() {
            return false;
        }
        let size = offer.body.len().saturating_add(offer.request_bytes);
        let Ok(mut q) = self.shared.queue.lock() else {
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
        self.shared.counts.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// The writer thread's state: the open hour, the folder's sizes and the seq.
struct Writer {
    shared: Arc<Shared>,
    knobs: Knobs,
    anchor: String,
    file: Option<File>,
    hour: Option<String>,
    sizes: BTreeMap<String, u64>,
    stopped_hour: Option<String>,
    seq: u64,
    callers: Callers,
    /// The table of callers is to be written: a call was refused, an hour began, or this process has not written it yet.
    callers_due: bool,
    callers_at: Instant,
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
            callers: Callers::new(fleetd_infra::proc::own_release().unwrap_or_else(|| "unknown".to_owned()), now() as u64),
            callers_due: true,
            callers_at: Instant::now(),
        }
    }

    fn run(mut self) {
        self.scan();
        let period = self.shared.period;
        let mut read_at = Instant::now();
        loop {
            let (seen, batch, gap) = {
                let mut q = self.shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                while q.items.is_empty() && q.seen.is_empty() && !q.closed {
                    let Some(remaining) = period.checked_sub(read_at.elapsed()).filter(|d| !d.is_zero()) else {
                        break;
                    };
                    q = self.shared.ready.wait_timeout(q, remaining).unwrap_or_else(|e| e.into_inner()).0;
                }
                if q.closed && q.items.is_empty() {
                    drop(q);
                    return self.keep_callers();
                }
                let batch: Vec<(f64, Offer)> = q.items.drain(..).collect();
                q.held = 0;
                q.busy = !batch.is_empty();
                (std::mem::take(&mut q.seen), batch, std::mem::take(&mut q.gap))
            };
            for sighting in seen {
                sighting.unit();
            }
            let tick_due = read_at.elapsed() >= period;
            fleetd_infra::dutyio::fold("front-record", || self.step(batch, gap, tick_due));
            if tick_due {
                read_at = Instant::now();
                if self.callers_due && self.callers_at.elapsed() >= period * CALLERS_EVERY {
                    self.keep_callers();
                }
            }
            self.shared.queue.lock().unwrap_or_else(|e| e.into_inner()).busy = false;
        }
    }

    /// Execute one writer pass: when a tick is due, refresh settings before writing so a live
    /// rollback (`cap = 0`) takes effect before the batch lands, then write the drained gap/batch.
    fn step(&mut self, batch: Vec<(f64, Offer)>, gap: u64, tick_due: bool) {
        if tick_due {
            self.refresh_knobs();
        }
        if gap > 0 {
            self.write(now(), vec![("gap", PyJson::int(gap as i64)), ("why", PyJson::str("the queue was full"))]);
        }
        // Every caller's unit first, before any line's hashing: a caller that has its answer soon goes.
        let units: Vec<String> = batch.iter().map(|(_, offer)| offer.from.as_ref().map_or("unknown", |from| from.unit()).to_owned()).collect();
        for ((at, offer), unit) in batch.into_iter().zip(units) {
            let doc = self.record(offer, unit);
            self.count_caller(at, &doc);
            self.write(at, doc);
        }
    }

    /// Count a recorded call as passed or refused; one the front did not judge, a command that ended otherwise, and a record cut to
    /// its op are neither.
    fn count_caller(&mut self, at: f64, doc: &[(&'static str, PyJson)]) {
        let holds = |key: &str| doc.iter().any(|(name, value)| *name == key && *value == PyJson::Bool(true));
        let refused = holds("refused");
        let Some(PyJson::Str(by)) = doc.iter().find(|(name, _)| *name == "unit").map(|(_, by)| by) else { return };
        if self.knobs.cap > 0 && (refused || holds("answer_ok") && !doc.iter().any(|(name, _)| *name == "rc")) {
            self.callers.count(by, &form_of(doc), refused, at as u64);
            self.callers_due |= refused;
        }
    }

    /// Add what was counted to the table on disk; what could not be written is kept for the next time.
    fn keep_callers(&mut self) {
        if self.knobs.cap == 0 || self.callers.rows.is_empty() {
            return;
        }
        self.callers_at = Instant::now();
        match self.callers.save(&self.shared.paths.folder, now() as u64) {
            Ok(()) => self.callers_due = false,
            Err(_) => self.shared.bump("writer_errors", 1),
        }
    }

    fn refresh_knobs(&mut self) {
        self.knobs = Knobs::read(&self.shared.paths.settings);
        self.shared.on.store(self.knobs.cap > 0, Ordering::Relaxed);
        self.shared.allow_len.store(self.knobs.allow.len(), Ordering::Relaxed);
        self.shared.cap_bytes.store(self.knobs.cap, Ordering::Relaxed);
    }

    /// Whether anything of this op's values is written: only then are they scanned and digested.
    fn keeps_values(&self, op: &str) -> bool {
        self.knobs.allow.iter().any(|pair| pair.strip_prefix(op).is_some_and(|rest| rest.starts_with(':')))
    }

    fn allowed(&self, op: &str, member: &str) -> bool {
        self.knobs.allow.contains(&format!("{op}:{member}")) || (member != "answer" && self.knobs.allow.contains(&format!("{op}:*")))
    }

    fn record(&self, offer: Offer, unit: String) -> Vec<(&'static str, PyJson)> {
        let op = offer.op.as_deref();
        let whole = op.is_some_and(|op| self.keeps_values(op));
        let answer: Option<Value> = if whole { serde_json::from_slice(&offer.body).ok() } else { None };
        let answer_ok = serde_json::from_slice::<AnswerOk>(&offer.body).ok();
        let why = match (&answer, &answer_ok) {
            (Some(answer), _) => redaction(op, &offer.fields, answer),
            (None, Some(_)) if !whole => named_redaction(op, &offer.fields),
            _ => Some("the answer does not decode".to_owned()),
        };
        if let Some(why) = why {
            self.shared.bump(&format!("redacted: {why}"), 1);
            return vec![("op", PyJson::opt(op)), ("redacted", PyJson::Str(why))];
        }
        let op = op.unwrap_or_default();
        let end = CommandEnd::of(op, &offer.body);
        let refused = end.refused() || answer_ok.as_ref().is_some_and(|a| {
            a.ok == Some(Value::Bool(false)) && !a.error.as_ref().and_then(Value::as_str).is_some_and(|why| NOT_JUDGED.contains(&why))
        });
        let mut doc = vec![("op", PyJson::str(op))];
        if let Some(verb) = offer.verb.as_deref().filter(|v| !v.is_empty()) {
            doc.push(("verb", PyJson::str(verb)));
        }
        if let Some((principal, seat)) = &offer.caller {
            doc.push(("principal", PyJson::str(principal)));
            doc.push(("seat", PyJson::opt(seat.as_deref())));
        }
        doc.push(("unit", PyJson::Str(unit)));
        if offer.no_key {
            doc.push(("no_key", PyJson::Bool(true)));
        }
        let members = offer.fields.iter().filter(|(name, _)| name.as_str() != "op");
        doc.push(("fields", PyJson::Object(members.clone().map(|(n, v)| (n.clone(), PyJson::int(canonical_len(v) as i64))).collect())));
        if let Some(words) = fleetd_infra::duty::words(&offer.fields) {
            doc.push(("shape", command_shape(&words)));
        }
        if let Some(form) = matches!(op, "hook" | "hook.policy").then(|| hook_form(&offer.fields)).flatten() {
            doc.push(("hook", form));
        }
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
        if let Some(io) = offer.io.as_ref().filter(|io| io.filled) {
            doc.push(("read_bytes", PyJson::int(io.rchar as i64)));
            doc.push(("syscalls", PyJson::int(io.syscalls as i64)));
        }
        doc.push(("answer_sha256", PyJson::Str(sha256_hex(&offer.body))));
        if let Some(answer) = &answer {
            doc.push(("answer_norm", PyJson::Str(sha256_hex(&canonical(&normalize(answer, &self.anchor))))));
        }
        doc.push(("answer_ok", answer_ok.and_then(|a| a.ok).as_ref().map_or(PyJson::Null, PyJson::from)));
        if end.rc != 0 {
            doc.push(("rc", PyJson::int(end.rc)));
        }
        if refused {
            doc.push(("refused", PyJson::Bool(true)));
        }
        if let Some(answer) = answer.as_ref().filter(|_| self.allowed(op, "answer")) {
            doc.push(("answer", PyJson::from(answer)));
        }
        doc.push(("touched", PyJson::Null));
        doc.push(("touched_why", PyJson::str(TOUCHED_WHY)));
        doc
    }

    fn write(&mut self, at: f64, doc: Vec<(&'static str, PyJson)>) {
        let hour = hour_of(at);
        // Off first, then the hour: a recorder that is off opens no hour file and writes no header or pack index.
        if self.knobs.cap == 0 || self.stopped_hour.as_deref() == Some(hour.as_str()) {
            return self.shared.bump("dropped_cap", 1);
        }
        if self.hour.as_deref() == Some(hour.as_str()) && self.file.is_none() {
            return self.shared.bump("writer_errors", 1);
        }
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
        let index = PyJson::obj([("hour", PyJson::str(hour)), ("pack", PyJson::Null), ("why", PyJson::str(PACK_NONE))]);
        (dumps(&header) + "\n", dumps_spaced(&index))
    }

    /// Open the hour and account for its actual file sizes, including a partial header or a replaced index.
    fn rotate(&mut self, hour: &str, header: &str, index: &str) {
        self.hour = Some(hour.to_owned());
        self.callers_due = true;
        let name = format!("{hour}.jsonl");
        let folder = &self.shared.paths.folder;
        let _ = fs::DirBuilder::new().mode(0o700).recursive(true).create(folder);
        self.file = open_no_follow(&folder.join(&name), OpenOptions::new().append(true).create(true).mode(0o600), true)
            .ok()
            .filter(|f| f.metadata().is_ok_and(|m| m.is_file()));
        if self.file.as_mut().is_some_and(|f| f.write_all(header.as_bytes()).is_ok()) {
            // Advisory sidecar beside the unsynced hour journal: atomic rename avoids torn reads
            // without forcing two fsync barriers per rotation (matching pk.atomic_write).
            if replace_unsynced(&folder.join(format!("{hour}.pack.json")), index.as_bytes(), ReplaceOptions { mode: 0o600 }).is_err() {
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
}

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
    }

    fn ping(n: usize) -> Offer {
        let mut fields = Map::new();
        fields.insert("op".into(), Value::from("ping"));
        fields.insert("n".into(), Value::from(n));
        Offer { op: Some("ping".into()), fields, caller: None, from: None, body: br#"{"ok":true}"#.to_vec(), request_bytes: 0, write: false, waits: false, deferred: false, joined: false, no_key: false, verb: None, io: None }
    }

    fn day_cap() -> Value {
        serde_json::json!({DAY_BYTES_KEY: 1 << 20})
    }

    fn absent(p: &Path) -> bool {
        !p.exists()
    }

    #[test]
    fn settings_that_do_not_read_record_nothing_and_create_nothing() {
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
            assert!(absent(&paths.folder), "{tag}: no recorder output");
        }
    }

    #[test]
    fn a_recorder_switched_off_creates_no_output() {
        let rig = rig("offquiet", serde_json::json!({DAY_BYTES_KEY: 0}));
        let rec = rig.recorder(Duration::from_millis(30));
        rec.start().unwrap();
        std::thread::sleep(Duration::from_millis(80));
        rec.close();
        let paths = rig.paths();
        assert!(absent(&paths.folder), "no folder, no hour file");
    }

    // danger: secret: with nothing allowed the recorder keeps no word anyone wrote; it keeps the listed members alone
    #[test]
    fn only_the_listed_members_keep_their_words() {
        let kept = |allow: Value| {
            let mut settings = day_cap();
            settings[ALLOW_KEY] = allow;
            let rig = rig("allow", settings);
            let w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
            let mut call = ping(0);
            call.fields.insert("text".into(), Value::from("a private word"));
            call.body = br#"{"ok":true,"said":"a private answer"}"#.to_vec();
            let line = dumps(&PyJson::Object(w.record(call, "unknown".to_owned()).into_iter().map(|(k, v)| (k.to_owned(), v)).collect()));
            (line.contains("a private word"), line.contains("a private answer"))
        };
        assert_eq!(kept(serde_json::json!([])), (false, false));
        assert_eq!(kept(serde_json::json!(["other:*"])), (false, false));
        assert_eq!(kept(serde_json::json!(["ping:text"])), (true, false));
        assert_eq!(kept(serde_json::json!(["ping:answer"])), (false, true));
    }

    // danger: secret: the form of a call is its flag names, kinds and hook names, never a word anyone wrote
    #[test]
    fn the_form_of_a_call_never_holds_a_planted_secret() {
        const PLANT: &str = "Zq7planted0value";
        let rig = rig("form", day_cap());
        let w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let line = |op: &str, fields: Value| {
            let mut call = ping(0);
            call.op = Some(op.into());
            call.fields = fields.as_object().unwrap().clone();
            dumps(&PyJson::Object(w.record(call, unit_of(std::process::id() as i32)).into_iter().map(|(k, v)| (k.to_owned(), v)).collect()))
        };
        let words = serde_json::json!(["task", "show", "task/12", "--as", PLANT, PLANT, format!("--token={PLANT}"), format!("--{PLANT}")]);
        let command = line("cli.run", serde_json::json!({"words": words}));
        assert!(!command.contains(PLANT) && command.contains(r#""flags":["--as","--token"]"#), "{command}");
        let payload = serde_json::json!({"hook_event_name": "PreToolUse", "tool_name": "Bash", "tool_input": {"command": PLANT}});
        let hook = line("hook", serde_json::json!({"event": PLANT, "payload": payload}));
        assert!(!hook.contains(PLANT) && hook.contains(r#""tool":"Bash""#), "{hook}");
        let named = line("hook", serde_json::json!({"event": "devin:PreToolUse", "payload": {"tool_name": "exec"}}));
        assert!(named.contains(r#""event":"devin:PreToolUse","tool":"exec""#), "{named}");
        // Nor does the table of callers, which outlives the lines by days.
        let mut w = w;
        let mut call = ping(0);
        (call.op, call.fields) = (Some("cli.run".into()), Map::from_iter([("words".to_owned(), words), (PLANT.to_owned(), Value::Null)]));
        call.body = br#"{"ok":true,"data":{"lines":[],"notes":["Zq7planted0value: no such flag"],"rc":2}}"#.to_vec();
        w.step(vec![(now(), call)], 0, false);
        w.keep_callers();
        let table = fs::read_to_string(rig.paths().folder.join(fleetd_release::release_follow_callers::TABLE)).unwrap();
        assert!(!table.contains(PLANT) && table.contains(r#" calls cli.run [? words] --as --token":{"before":[0,0]"#) && table.contains(r#""now":[0,1]"#), "{table}");
    }

    // danger: secret: words after bare `--`, secret-shaped flags, and secret-shaped hook names never enter shape, hook, or form_of
    #[test]
    fn bare_double_dash_stops_flag_scanning_and_secret_shaped_flags_and_hooks_are_excluded() {
        let rig = rig("formcure", day_cap());
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let sk_flag = format!("--{}{}", "sk-", "a".repeat(24));
        let ghp_flag = format!("--{}{}", "ghp_", "b".repeat(30));
        let mcp_sk = format!("mcp__{}{}", "sk-", "c".repeat(24));
        let mcp_ghp = format!("mcp__srv__{}{}", "ghp_", "d".repeat(30));

        // (a) bare `--` stops flag scanning in both shape.flags and form_of / callers.json.
        let after_sep = serde_json::json!(["fleet", "chat", "post", "--room", "ops", "--", "--private-note", "--other=1"]);
        let mut call_sep = ping(0);
        call_sep.op = Some("cli.run".into());
        call_sep.fields = Map::from_iter([("words".to_owned(), after_sep)]);
        let doc_sep = w.record(call_sep, "svc.service".to_owned());
        let line_sep = dumps(&PyJson::Object(doc_sep.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect()));
        assert!(!line_sep.contains("--private-note") && !line_sep.contains("--other"), "{line_sep}");
        assert!(line_sep.contains(r#""flags":["--room"]"#), "{line_sep}");
        let form_sep = form_of(&doc_sep);
        assert!(!form_sep.contains("--private-note") && !form_sep.contains("--other") && form_sep.contains("--room"), "{form_sep}");

        // (b) a secret-shaped flag is excluded from shape.flags and form_of (including synthetic shape.flags in form_of).
        let secret_words = serde_json::json!(["fleet", "chat", "post", "--room", "ops", &sk_flag]);
        let mut call_secret = ping(0);
        call_secret.op = Some("cli.run".into());
        call_secret.fields = Map::from_iter([("words".to_owned(), secret_words)]);
        let doc_secret = w.record(call_secret, "svc.service".to_owned());
        let line_secret = dumps(&PyJson::Object(doc_secret.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect()));
        assert!(!line_secret.contains(&sk_flag) && line_secret.contains(r#""flags":["--room"]"#), "{line_secret}");
        let form_secret = form_of(&doc_secret);
        assert!(!form_secret.contains(&sk_flag) && form_secret.contains("--room"), "{form_secret}");
        let synthetic_flags = vec![
            ("op", PyJson::str("cli.run")),
            ("shape", PyJson::Object(vec![("flags".to_owned(), PyJson::Array(vec![PyJson::str("--ok"), PyJson::str(&sk_flag), PyJson::str(&ghp_flag)]))])),
        ];
        let synthetic_form = form_of(&synthetic_flags);
        assert!(!synthetic_form.contains(&sk_flag) && !synthetic_form.contains(&ghp_flag) && synthetic_form.contains("--ok"), "{synthetic_form}");

        // (c) a secret-shaped hook tool_name is excluded from hook_form and form_of, while normal mcp__server__tool stays kept.
        let hook_fields = |tool: &str| {
            Map::from_iter([
                ("event".to_owned(), Value::from("PreToolUse")),
                ("payload".to_owned(), serde_json::json!({"tool_name": tool})),
            ])
        };
        for bad_tool in [&mcp_sk, &mcp_ghp] {
            let rendered = dumps(&hook_form(&hook_fields(bad_tool)).expect("event kept"));
            assert!(!rendered.contains(bad_tool.as_str()) && rendered.contains(r#""event":"PreToolUse""#), "{rendered}");
        }
        let good_mcp_json = dumps(&hook_form(&hook_fields("mcp__server__tool")).expect("event and tool kept"));
        assert!(good_mcp_json.contains(r#""tool":"mcp__server__tool""#), "{good_mcp_json}");

        let synthetic_hook = vec![
            ("op", PyJson::str("hook")),
            ("hook", PyJson::Object(vec![("event".to_owned(), PyJson::str("PreToolUse")), ("tool".to_owned(), PyJson::str(&mcp_sk))])),
        ];
        let synthetic_hook_form = form_of(&synthetic_hook);
        assert!(!synthetic_hook_form.contains(&mcp_sk) && synthetic_hook_form.contains("PreToolUse"), "{synthetic_hook_form}");

        // End-to-end through Writer::step and callers.json: none of the excluded tokens appear, normal mcp__server__tool does.
        let mut c1 = ping(0);
        c1.op = Some("cli.run".into());
        c1.fields = Map::from_iter([("words".to_owned(), serde_json::json!(["fleet", "chat", "post", "--", "--private-note"]))]);
        let mut c2 = ping(0);
        c2.op = Some("cli.run".into());
        c2.fields = Map::from_iter([("words".to_owned(), serde_json::json!(["fleet", "chat", "post", &sk_flag]))]);
        let mut c3 = ping(0);
        c3.op = Some("hook".into());
        c3.fields = hook_fields(&mcp_sk);
        let mut c4 = ping(0);
        c4.op = Some("hook".into());
        c4.fields = hook_fields("mcp__server__tool");
        w.step(vec![(now(), c1), (now(), c2), (now(), c3), (now(), c4)], 0, false);
        w.keep_callers();
        let table = fs::read_to_string(rig.paths().folder.join(fleetd_release::release_follow_callers::TABLE)).unwrap();
        assert!(!table.contains("--private-note") && !table.contains(&sk_flag) && !table.contains(&mcp_sk), "{table}");
        assert!(table.contains("hook PreToolUse mcp__server__tool"), "{table}");
    }

    fn on_disk(dir: &Path) -> u64 {
        fs::read_dir(dir).map(|d| d.filter_map(|e| e.ok()).map(|e| e.metadata().unwrap().len()).sum()).unwrap_or(0)
    }

    #[test]
    // The cap budgets the hour journals and their pack sidecars (divergence frontrecord-cap-holds-hour-files-and-sidecars).
    fn every_hour_file_and_pack_sidecar_is_held_under_the_cap() {
        let rig = rig("capdisk", serde_json::json!({DAY_BYTES_KEY: 3000}));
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
        let rig = rig("caphistory", day_cap());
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
        let rig = rig("capledger", day_cap());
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
        let rig = rig("capunlink", day_cap());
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
        const CHILD: &str = "FLEET_RECORDER_PARTIAL_ROW_CHILD";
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
        let rig = rig("partialrow", day_cap());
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
        let rig = rig("capnone", serde_json::json!({DAY_BYTES_KEY: 50}));
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        w.write(1_800_000_000.0, vec![("op", PyJson::str("ping"))]);
        assert_eq!(w.shared.count("dropped_cap"), 1);
        assert_eq!(on_disk(&rig.paths().folder), 0, "no header, hour file or pack index for a line that is dropped");
    }

    #[test]
    fn a_dropped_call_is_a_gap_line_and_a_count() {
        let rig = rig("gap", serde_json::json!({DAY_BYTES_KEY: 64 << 20}));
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
        let rig = rig("cap0", serde_json::json!({DAY_BYTES_KEY: 0}));
        let rec = rig.recorder(Duration::from_millis(50));
        assert!(!rec.on() && !rec.offer(ping(0)));
        rec.start().unwrap();
        fs::write(rig.dir.join(SETTINGS_FILE), day_cap().to_string()).unwrap();
        let until = Instant::now() + Duration::from_secs(5);
        while !rec.on() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(rec.offer(ping(1)));
        assert!(rec.flush(Duration::from_secs(5)));
        fs::write(rig.dir.join(SETTINGS_FILE), serde_json::json!({DAY_BYTES_KEY: 0}).to_string()).unwrap();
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
    fn past_the_cap_the_oldest_hour_goes_first() {
        let rig = rig("trim", serde_json::json!({DAY_BYTES_KEY: 1000000}));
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
        // A key given to a project is kept in no shape, whatever stands beside it.
        assert!(redaction(Some("cli.run"), &with("words", serde_json::json!(["projects", "account", "alpha", "--api-key", "--apply"])), &answer).is_some());
        assert!(redaction(Some("cli.run"), &with("words", serde_json::json!(["room", "join", "https://home.example.org", "alpha"])), &answer).is_some());
        assert!(redaction(Some("cli.run"), &with("words", serde_json::json!(["room", "fleets"])), &answer).is_none());
        let planted = format!("sk-planted{}", "Q".repeat(24));
        assert!(redaction(Some("chat.post"), &with("text", Value::from(planted)), &answer).is_some());
        assert!(redaction(Some("chat.rows"), &empty, &serde_json::json!({"ok": true, "data": {"seed_hex": "00"}})).is_some());
        assert!(redaction(Some("chat.rows"), &with("room", Value::from("r")), &answer).is_none());
    }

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

    #[test]
    fn recorder_metadata_writes_do_not_fsync() {
        const CHILD: &str = "FLEET_RECORDER_NO_FSYNC_CHILD";
        if std::env::var_os(CHILD).is_none() {
            // Run alone in a child process so sibling unit tests cannot bump the process-wide synced_replaces counter.
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "recorder::tests::recorder_metadata_writes_do_not_fsync", "--nocapture"])
                .env(CHILD, "1")
                .output()
                .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(
                output.status.success() && stdout.contains("1 passed"),
                "{}\n{stdout}\n{stderr}",
                output.status
            );
            return;
        }
        use std::os::unix::fs::PermissionsExt;
        let rig = rig("nofsync", day_cap());
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        let at = 1_800_000_000.0;
        let before = fleetd_infra::fs::synced_replaces();
        w.write(at, vec![("op", PyJson::str("ping"))]);
        let delta = fleetd_infra::fs::synced_replaces() - before;
        assert_eq!(delta, 0, "recorder metadata writes (pack.json) must not fsync, saw {delta} synced_replaces");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&rig.paths().folder.join(format!("{}.pack.json", hour_of(at)))), 0o600);
    }

    #[test]
    fn a_due_tick_reads_a_rollback_before_the_batch_is_written() {
        let rig = rig("tickbatch", day_cap());
        let mut w = Writer::new(Arc::clone(&rig.recorder(SETTINGS_S).shared), Knobs::read(&rig.paths().settings));
        fs::write(rig.dir.join(SETTINGS_FILE), serde_json::json!({DAY_BYTES_KEY: 0}).to_string()).unwrap();
        w.step(vec![(1_800_000_000.0, ping(0))], 0, true);
        assert!(!w.shared.on.load(Ordering::Relaxed));
        assert_eq!(w.shared.count("written"), 0);
        assert_eq!(w.shared.count("dropped_cap"), 1);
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
            serde_json::json!({DAY_BYTES_KEY: 1 << 20}).to_string(),
        )
        .unwrap();
        let paths = Paths {
            folder: dir.join("rec"),
            settings: dir.join(SETTINGS_FILE),
            home: dir.to_string_lossy().into_owned(),
            state_root: dir.to_string_lossy().into_owned(),
        };
        let rec = Recorder::new(paths, SETTINGS_S);
        let accepted = rec.offer(Offer {
            op: Some("ping".into()),
            fields: Map::new(),
            caller: None,
            from: None,
            body: br#"{"ok":true}"#.to_vec(),
            request_bytes: usize::MAX,
            write: false,
            waits: false,
            deferred: false,
            joined: false,
            no_key: false,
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
            serde_json::json!({DAY_BYTES_KEY: 1 << 20}).to_string(),
        )
        .unwrap();
        let paths = Paths {
            folder: dir.join("rec"),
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
            from: None,
            body: br#"{"error":"handler_deadline","ok":false}"#.to_vec(),
            request_bytes: 64,
            write: true,
            waits: false,
            deferred: false,
            joined: false,
            no_key: false,
            verb: Some("gate".into()),
            io: None,
        }, "unknown".to_owned());
        assert!(first.iter().any(|(k, v)| *k == "verb" && matches!(v, PyJson::Str(s) if s == "gate")));
        assert!(!first.iter().any(|(k, _)| *k == "joined"), "initial try must omit joined");

        let joined = writer.record(Offer {
            op: Some("cli.run".into()),
            fields,
            caller: None,
            from: None,
            body: br#"{"error":"handler_deadline","ok":false}"#.to_vec(),
            request_bytes: 64,
            write: true,
            waits: false,
            deferred: false,
            joined: true,
            no_key: false,
            verb: Some("gate".into()),
            io: None,
        }, "unknown".to_owned());
        assert!(joined.iter().any(|(k, v)| *k == "joined" && matches!(v, PyJson::Bool(true))));
        assert!(joined.iter().any(|(k, v)| *k == "verb" && matches!(v, PyJson::Str(s) if s == "gate")));
        writer.write(1_797_183_000.0, joined);
        let _ = fs::remove_dir_all(&dir);
    }
}
