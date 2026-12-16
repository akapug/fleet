//! The posture files' ONE writer, in Rust: `owner-away` (the away flag) and `owner-notice` (the
//! standing notice), beside the presence-latch spelling the `turn_door` settle advances.
//!
//! THE GEN3 PORT (cbdf06f02805's `settle_posture.rs`, itself the hooks-side home of
//! `ownerposture`/`ownernotice`/`away`'s writers). The away flag is published create-only by hard
//! link and the notice by atomic rename, both staged through a held file descriptor (mkstemp's
//! contract: the name can never be re-followed). The flag body is `declared by <who> (<prov>)\n`;
//! the notice body is `json.dumps(rec, ensure_ascii=False) + "\n"` in Python's DEFAULT separators
//! (`, `/`: `), NOT the indent=2 spelling the ledger writers use. A reader on the Python side
//! (`ownernotice.read_notice` -> `_typed`) parses these bytes and refuses what it cannot type, so
//! a byte off here is a notice the console calls UNKNOWN while the turn believes it wrote it.
//!
//! SETTINGS arrive as the call's effective map (`record::Env::settings`), with
//! [`crate::facts::catalog_default`] standing in for a key the map does not carry — the gen3
//! `crate::settings::get(state_root, key)` read, resolved once by the composition instead of per
//! call.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Read;
use std::path::{Path, PathBuf};

use fleetd_infra::pyjson::{self, PyJson};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};

type Settings = BTreeMap<String, Value>;

/// `ownernotice.NOTICE_NAME`: the standing notice's file name, the flag's sibling.
pub(crate) const NOTICE_NAME: &str = "owner-notice";
/// `away.LIFT_VERB`: `/back` lifts the flag instead of declaring it.
pub(crate) const LIFT_VERB: &str = "/back";
/// `away.PRESENT` / `away.PRESENCE_OWED`: the two legacy plain-word latch bodies.
const PRESENT: &str = "present";
const PRESENCE_OWED: &str = "owed";

/// gen3 `ownerposture.declare`/`lift`/`write_notice`'s shared outcome shape `(word, detail)`:
/// `word` is `"away"|"already"|"back"|"refused"` for the flag; `detail` is the standing
/// declarer or the refusal's why. `None` alone is Python's `None` return.
pub(crate) type Outcome = Option<(String, Option<String>)>;

// ------------------------------------------------------------------ paths -----

/// `away._presence_path`'s store: gen3 `home.chat_dir_resolved` — `FLEET_CHAT_DIR`/`MELD_CHAT_DIR`
/// when set, else the caller's bound chat dir, else `<state_root>/chat`. The production path passes
/// the call's already-resolved store (`crate::facts::call_chat_dir`); this is the module's own
/// spelling for tests and any caller that binds one.
#[allow(dead_code)] // the parity tooth resolves the store through this
pub(crate) fn chat_dir(global_dir: &Path, bound: Option<&Path>, env: &BTreeMap<String, String>) -> PathBuf {
    if let Some(named) = env
        .get("FLEET_CHAT_DIR")
        .or_else(|| env.get("MELD_CHAT_DIR"))
        .filter(|s| !s.is_empty())
    {
        return PathBuf::from(named);
    }
    if let Some(bound) = bound {
        return bound.to_path_buf();
    }
    global_dir.join("chat")
}

/// `away.marker_path()`: `<chat_dir>/owner-away`. `Err` is Python's `MarkerUnresolvable` — the
/// store could not be located, so no flag path can be honest, and a caller must refuse rather
/// than write somewhere a reader does not look.
pub(crate) fn marker_path(chat_dir: &Path) -> Result<PathBuf, String> {
    if chat_dir.as_os_str().is_empty() {
        return Err("chat store path is empty".to_string());
    }
    // The flag's file is the keeper's (fleetd-chat owneraway, one_copy owner_away_has_one_writer_and_one_reader).
    Ok(fleetd_chat::owneraway::path(chat_dir))
}

/// `ownernotice.notice_path()`: the flag's sibling, so both facts share one private directory.
pub(crate) fn notice_path(chat_dir: &Path) -> Result<PathBuf, String> {
    let flag = marker_path(chat_dir)?;
    Ok(flag.with_file_name(NOTICE_NAME))
}

// ------------------------------------------------------------- settings -----

/// `settings.get(key)` with the catalog default standing in, the gen5 spelling of gen3's
/// `crate::settings::get(state_root, key)` (which already folded the shipped default in).
fn setting<'a>(settings: &'a Settings, key: &str) -> Option<&'a Value> {
    settings.get(key).or_else(|| crate::facts::catalog_default(key))
}

/// `str(v or "")` over a settings `Value`.
fn py_str_or_empty(v: &Value) -> String {
    if !crate::facts::truthy(v) {
        return String::new();
    }
    match v {
        Value::String(s) => s.clone(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n
            .as_i64()
            .map(|i| i.to_string())
            .or_else(|| n.as_f64().map(fleetd_infra::pyjson::float_repr))
            .unwrap_or_default(),
        other => pyjson::dumps(&PyJson::from(other)),
    }
}

/// `away.prompt_door_prefix`: shipped default `"owner-prompt:"`; a falsy setting reads "".
pub(crate) fn prompt_door_prefix(settings: &Settings) -> String {
    match setting(settings, "away.prompt_door_prefix") {
        Some(v) => py_str_or_empty(v),
        None => "owner-prompt:".to_string(),
    }
}

/// `away.prompt_verbs`: the shipped tuple `("/away","/afk","/back")`; a list setting replaces it.
pub(crate) fn prompt_verbs(settings: &Settings) -> Vec<String> {
    match setting(settings, "away.prompt_verbs") {
        Some(Value::Array(items)) => items.iter().filter_map(|v| v.as_str().map(str::to_string)).collect(),
        _ => vec!["/away".to_string(), "/afk".to_string(), "/back".to_string()],
    }
}

/// `ownernotice.notice_max`: the `away.notice_max` setting, shipped default 240; NO clamp —
/// Python compares raw, so a string setting would raise there and a numeric one is the int.
pub(crate) fn notice_max(settings: &Settings) -> i64 {
    setting(settings, "away.notice_max")
        .and_then(|v| v.as_i64().or_else(|| v.as_f64().map(|f| f as i64)))
        .unwrap_or(240)
}

// ---------------------------------------------------------------- owner -----

/// `machine.owner_names()`: `chat.owner_names` (stripped, lowercased), else the login, else
/// `{"owner"}`. Advisory, as the rail is.
pub(crate) fn owner_names(settings: &Settings) -> BTreeSet<String> {
    let names: BTreeSet<String> = setting(settings, "chat.owner_names")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(|n| n.trim().to_lowercase())
        .filter(|n| !n.is_empty())
        .collect();
    if !names.is_empty() {
        return names;
    }
    if let Some(login) = getuser() {
        return BTreeSet::from([login.to_lowercase()]);
    }
    BTreeSet::from(["owner".to_string()])
}

/// `ownerqueue.owner_name()`: `sorted(machine.owner_names())[0]`.
pub(crate) fn owner_name(settings: &Settings) -> String {
    owner_names(settings).into_iter().next().unwrap_or_else(|| "owner".to_string())
}

/// `getpass.getuser()`: LOGNAME, USER, LNAME, USERNAME, then `pwd.getpwuid(os.getuid())[0]`
/// (the `/etc/passwd` name for this uid). The passwd rung is NOT optional: with the shipped
/// `chat.owner_names=[]` the owner name is the login, and a host whose env carries no USER/LOGNAME
/// (a bare systemd unit, a cron) would otherwise name the declarer "owner" where Python names it
/// by login — a live byte split in the away marker.
pub(crate) fn getuser() -> Option<String> {
    for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    let uid = proc_uid()?;
    let text = String::from_utf8(fleetd_infra::fs::read_regular(Path::new("/etc/passwd")).ok()?).ok()?;
    for line in text.lines() {
        let mut fields = line.split(':');
        let name = fields.next().unwrap_or("");
        let _pass = fields.next();
        let u = fields.next().unwrap_or("");
        if u.parse::<u32>().ok() == Some(uid) && !name.is_empty() {
            return Some(name.to_string());
        }
    }
    None
}

/// The real uid from `/proc/self/status`'s `Uid:` line (first field), no libc/passwd dependency.
fn proc_uid() -> Option<u32> {
    let text = String::from_utf8(fleetd_infra::fs::read_regular(Path::new("/proc/self/status")).ok()?).ok()?;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix("Uid:") {
            return rest.split_whitespace().next()?.parse().ok();
        }
    }
    None
}

// ---------------------------------------------------------------- rails -----

/// `away.is_owner_rail`: web/tui/telegram, or a door that starts with the prompt-door prefix and
/// is longer than it (a bare prefix is not a door). `len` counts code points, as Python's does.
pub(crate) fn is_owner_rail(door: Option<&str>, settings: &Settings) -> bool {
    let Some(door) = door else { return false };
    if matches!(door, "web" | "tui" | "telegram") {
        return true;
    }
    let prefix = prompt_door_prefix(settings);
    !prefix.is_empty() && door.starts_with(&prefix) && door.chars().count() > prefix.chars().count()
}

// -------------------------------------------------------------- declare -----

/// `ownerposture.declare(seat=seat)` — the `fleet away` arm and the prompt door's `/away` both land
/// here. `who`/`prov` name the declarer: a seat declares under its own name and provenance "key".
/// Publishes create-only by hard link: complete or absent, never a half-written flag.
pub(crate) fn declare(chat_dir: &Path, who: &str, prov: &str) -> Result<(String, Option<String>), String> {
    marker_path(chat_dir)?;
    // The keeper writes the flag (fleetd-chat owneraway::declare: staged, linked create-only, complete or absent).
    Ok(match fleetd_chat::owneraway::declare(chat_dir, who, prov)? {
        fleetd_chat::owneraway::Declared::Published => ("away".to_string(), None),
        fleetd_chat::owneraway::Declared::Standing(line) => ("already".to_string(), line),
    })
}

/// `ownerposture.lift()`: remove the flag. One syscall; identity cannot refuse it.
pub(crate) fn lift(chat_dir: &Path) -> Result<(String, Option<String>), String> {
    marker_path(chat_dir)?;
    Ok(if fleetd_chat::owneraway::lift(chat_dir)? { ("back".to_string(), None) } else { ("already".to_string(), None) })
}

// --------------------------------------------------------------- notice -----

/// `ownernotice.write_notice(text, by)` where `by` is the prompt door (`owner-prompt:<seat>`).
/// Writes `{v,text,by,door,ts}` as Python's default-spelling `json.dumps` + "\n", then reads it
/// back: a write the reader cannot type is reported as not-written, so the turn never believes a
/// notice the console will call UNKNOWN.
pub(crate) fn write_notice(
    chat_dir: &Path,
    settings: &Settings,
    text: &str,
    door: &str,
) -> (Option<Value>, Option<String>) {
    let text = collapse_ws(text);
    if text.is_empty() {
        return (None, Some("a notice needs some words".to_string()));
    }
    let cap = notice_max(settings);
    let n = text.chars().count() as i64;
    if n > cap {
        return (None, Some(format!("a notice is at most {cap} characters and this one is {n}")));
    }
    let path = match notice_path(chat_dir) {
        Ok(p) => p,
        Err(e) => return (None, Some(format!("cannot set the notice: {e}"))),
    };
    let parent = match path.parent() {
        Some(p) => p.to_path_buf(),
        None => return (None, Some("cannot set the notice: no parent".to_string())),
    };
    let d = match private_parent(&parent) {
        Ok(d) => d,
        Err(e) => return (None, Some(e)),
    };
    let path = d.join(path.file_name().unwrap_or_default());
    let rec = notice_record(&text, &owner_name(settings), door);
    let body = notice_bytes(&rec);
    // Staged 0600 beside it and renamed over it (gen3 mkstemp + os.replace): the infra's one atomic replace.
    if let Err(e) = fleetd_infra::fs::replace_atomic(&path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }) {
        return (None, Some(format!("could not write the notice at {}: {e}", path.display())));
    }
    // `ownernotice.read_notice(path)` -> SET with the same text, else the write is not trustworthy.
    let back = read_notice(&path, settings);
    let state = back.get("state").and_then(Value::as_str).unwrap_or("");
    let got = back.get("text").and_then(Value::as_str).unwrap_or("");
    if state != "set" || got != text {
        let why = back
            .get("why")
            .and_then(Value::as_str)
            .or_else(|| back.get("state").and_then(Value::as_str));
        return (None, Some(format!(
            "the notice was written, but reading it back did not show it, so agents may not see it: {}",
            why.unwrap_or("unknown")
        )));
    }
    (Some(back), None)
}

/// The notice record `{v:1, text, by, door, ts}` — insertion order matters only for the compact
/// spelling; `dumps_spaced_utf8` prints the pairs in their stored order, and Python's `json.dumps`
/// preserves dict insertion order, so this order reproduces Python's bytes for a fixed clock.
fn notice_record(text: &str, by: &str, door: &str) -> PyJson {
    PyJson::obj([
        ("v", PyJson::int(1)),
        ("text", PyJson::str(text)),
        ("by", PyJson::str(by)),
        ("door", PyJson::str(door)),
        ("ts", PyJson::str(&now_ts())),
    ])
}

/// `json.dumps(rec, ensure_ascii=False) + "\n"`: DEFAULT separators `", "`/`": "`, a trailing
/// newline. This is NOT the indent=2 `write_py_json` spelling.
fn notice_bytes(rec: &PyJson) -> String {
    format!("{}\n", pyjson::dumps_spaced_utf8(rec))
}

/// `ownernotice.read_notice(path)` + `_typed`: the standing notice as a `{"state": ...}` object
/// with SET carrying text/by/door/ts. O_NOFOLLOW — a symlink at the path is not the owner's notice.
pub(crate) fn read_notice(path: &Path, settings: &Settings) -> Value {
    let mut out = Map::new();
    let mut f = match open_nofollow_plain(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            out.insert("state".into(), Value::String("none".into()));
            return Value::Object(out);
        }
        Err(e) => {
            out.insert("state".into(), Value::String("unknown".into()));
            out.insert(
                "why".into(),
                Value::String(format!("cannot read the notice at {}: {}", path.display(), py_oserror(&e))),
            );
            return Value::Object(out);
        }
    };
    let mut raw = Vec::new();
    if std::io::Read::by_ref(&mut f).take(8192).read_to_end(&mut raw).is_err() {
        out.insert("state".into(), Value::String("unknown".into()));
        out.insert(
            "why".into(),
            Value::String(format!("the notice at {} is unreadable (OSError)", path.display())),
        );
        return Value::Object(out);
    }
    let Ok(text) = String::from_utf8(raw) else {
        out.insert("state".into(), Value::String("unknown".into()));
        out.insert(
            "why".into(),
            Value::String(format!("the notice at {} is unreadable (UnicodeDecodeError)", path.display())),
        );
        return Value::Object(out);
    };
    // `JsonValue::parse` refuses a duplicate field at any depth; `decode_strict` is its gen5 twin.
    let Ok(v) = fleetd_infra::json::decode_strict(text.as_bytes()) else {
        out.insert("state".into(), Value::String("unknown".into()));
        out.insert(
            "why".into(),
            Value::String(format!("the notice at {} is unreadable (JSONDecodeError)", path.display())),
        );
        return Value::Object(out);
    };
    typed_notice(&v, settings)
}

/// `ownernotice._typed(rec)`: SET / UNKNOWN / IGNORED on the record's own fields.
fn typed_notice(v: &Value, settings: &Settings) -> Value {
    let mut out = Map::new();
    let text = v.get("text").and_then(Value::as_str);
    let cap = notice_max(settings);
    let ok_text = text.filter(|t| !t.trim().is_empty() && t.chars().count() as i64 <= cap);
    let Some(text) = ok_text else {
        out.insert("state".into(), Value::String("unknown".into()));
        out.insert(
            "why".into(),
            Value::String("the notice file does not hold a notice this console wrote".into()),
        );
        return Value::Object(out);
    };
    let door = v.get("door").and_then(Value::as_str);
    if !is_owner_rail(door, settings) {
        out.insert("state".into(), Value::String("ignored".into()));
        out.insert(
            "why".into(),
            Value::String(format!(
                "the file names door {}, which is not one of the owner's doors",
                py_repr_value(v.get("door").unwrap_or(&Value::Null))
            )),
        );
        return Value::Object(out);
    }
    let ts = v.get("ts").and_then(Value::as_str).unwrap_or("").to_string();
    let by = v.get("by").and_then(Value::as_str).unwrap_or("").to_string();
    out.insert("state".into(), Value::String("set".into()));
    out.insert("text".into(), Value::String(text.to_string()));
    out.insert("by".into(), Value::String(by));
    out.insert("door".into(), Value::String(door.unwrap_or("").to_string()));
    out.insert("ts".into(), Value::String(ts));
    Value::Object(out)
}

// ------------------------------------------------------- private parent -----

/// `ownerposture._private_parent`: the keeper's (fleetd-chat owneraway::private_parent), one bar for the flag and the notice.
pub(crate) fn private_parent(d: &Path) -> Result<PathBuf, String> {
    fleetd_chat::owneraway::private_parent(d)
}


// --------------------------------------------------------------- files -----

/// `os.open(path, O_RDONLY|O_NOFOLLOW|O_CLOEXEC)`, opened non-blocking and kept only when it is a regular file: a FIFO
/// or device named like the notice never parks a hook (neon 4df1d0e6 P1); it reads as the error it is.
pub(crate) fn open_nofollow_plain(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    let f = fleetd_infra::fs::open_no_follow(path, &mut options, true)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    Ok(f)
}

/// `exc.strerror or str(exc)` for the posture readers' why strings.
pub(crate) fn py_oserror(e: &std::io::Error) -> String {
    let s = e.to_string();
    s.split(" (os error").next().unwrap_or(s.as_str()).to_string()
}

/// Python's `repr()` of a JSON value for a why string: a string gets single-quoted repr, other
/// scalars their `str`, containers their compact Python-canonical JSON. Only reachable on the
/// `IGNORED` why path, so the exact quoting matters only for the notice file's `door` field.
fn py_repr_value(v: &Value) -> String {
    match v {
        Value::String(s) => py_repr(s),
        Value::Null => "None".to_string(),
        Value::Bool(b) => if *b { "True" } else { "False" }.to_string(),
        Value::Number(n) => n.to_string(),
        other => pyjson::dumps_utf8(&PyJson::from(other)),
    }
}

/// Python `repr(str)`: single quotes unless the body holds one and no double quote; `'`/`\`
/// escaped; `\n`, `\t`, `\r` named. The shapes a notice `door` takes never need more.
fn py_repr(s: &str) -> String {
    let quote = if s.contains('\'') && !s.contains('"') { '"' } else { '\'' };
    let mut out = String::new();
    out.push(quote);
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c == quote => {
                out.push('\\');
                out.push(c);
            }
            c => out.push(c),
        }
    }
    out.push(quote);
    out
}

/// `str.split()` collapsed to one space: the notice body's own normalisation.
fn collapse_ws(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `pk.now_ts()`: `epoch_ts(time.time())` = `"%Y-%m-%dT%H:%M:%SZ"` UTC.
fn now_ts() -> String {
    UtcTimestamp::now()
        .map(|t| t.format_utc_seconds())
        .unwrap_or_else(|| "1970-01-01T00:00:00Z".to_string())
}

// ---------------------------------------------------- presence latch ------

/// `away._presence_empty()`: the latch's zero state, in Python's fixed key order —
/// `_presence_empty()` builds `{"v":1,"count":0,"owed":false,"owner":null,"owner_cut":null,
/// "done":null,"door":null}` and `dict.update` never reorders a key that already exists, so every
/// `_presence_stop` / `_turn_door` write keeps this order however many keys it updates.
/// [`PyJson::Object`] keeps the pairs' order, which is what makes the dump byte-exact; a sorted
/// map here was a live byte split gen3 cured in this same hotfix.
pub(crate) fn presence_empty() -> PyJson {
    PyJson::obj([
        ("v", PyJson::int(1)),
        ("count", PyJson::int(0)),
        ("owed", PyJson::Bool(false)),
        ("owner", PyJson::Null),
        ("owner_cut", PyJson::Null),
        ("done", PyJson::Null),
        ("door", PyJson::Null),
    ])
}

/// `away._presence_state(path)`: one atomic latch, preserving the legacy integer/present/owed
/// records. Missing -> zero; malformed -> UNKNOWN (None), never a fresh writable state that could
/// forget a completion and count a retry twice. Byte-for-byte the Python validity rules.
pub(crate) fn presence_state(path: &Path) -> Option<PyJson> {
    // Never through a link and never a FIFO (neon 4df1d0e6 P1): a latch that is not a regular file is UNKNOWN.
    let raw = match fleetd_infra::fs::read_regular(path) {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(presence_empty()),
        Err(_) => return None,
    };
    let raw = String::from_utf8(raw).ok()?;
    let raw = raw.trim();
    let mut state = presence_empty();
    if raw == PRESENCE_OWED || raw == PRESENT {
        state.set("owed", PyJson::Bool(raw == PRESENCE_OWED));
        return Some(state);
    }
    // `JsonValue::parse` refuses a duplicate field at any depth; `loads_strict` is its gen5 twin.
    let value = pyjson::loads_strict(raw)?;
    match &value {
        PyJson::Int(d) if py_int_nonneg(d) => {
            state.set("count", PyJson::Int(d.clone()));
            Some(state)
        }
        PyJson::Object(pairs) => {
            if value.get("v") != Some(&PyJson::int(1)) {
                return None;
            }
            match value.get("count") {
                Some(PyJson::Int(d)) if py_int_nonneg(d) => {}
                _ => return None,
            }
            match value.get("owed") {
                Some(PyJson::Bool(_)) => {}
                _ => return None,
            }
            match value.get("owner") {
                None | Some(PyJson::Null) | Some(PyJson::Str(_)) => {}
                _ => return None,
            }
            for (key, size) in [("owner_cut", 3usize), ("done", 4), ("door", 4)] {
                let Some(mark) = value.get(key) else { continue };
                if matches!(mark, PyJson::Null) {
                    continue;
                }
                let PyJson::Array(items) = mark else { return None };
                if items.len() != size {
                    return None;
                }
                for n in items.iter().take(3) {
                    match n {
                        PyJson::Int(d) if py_int_nonneg(d) => {}
                        _ => return None,
                    }
                }
                if size == 4 {
                    match items.get(3) {
                        Some(PyJson::Str(s)) if !s.is_empty() => {}
                        _ => return None,
                    }
                }
            }
            // `state.update(value)`: every present key replaces the zero/default, in place when the
            // key already stands and appended in file order when it does not — Python's dict.update.
            for (k, v) in pairs {
                state.set(k, v.clone());
            }
            Some(state)
        }
        _ => None,
    }
}

/// A `PyJson::Int`'s digits name a non-negative int, as gen3's `JsonValue::Int(n) if *n >= 0`.
fn py_int_nonneg(digits: &str) -> bool {
    digits.parse::<i64>().is_ok_and(|n| n >= 0)
}

/// `pk.atomic_write(path, json.dumps(state))`: Python's DEFAULT `json.dumps` spelling (`, `/`: `,
/// ensure_ascii=True's default), written to a pid-unique temp and renamed into place. Returns the
/// bytes written so a caller can assert the parity tooth's exact body.
pub(crate) fn write_presence(path: &Path, state: &PyJson) -> Result<String, String> {
    let body = pyjson::dumps_spaced(&presence_py(state));
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    // Staged 0600 and renamed into place by the infra's one atomic replace: never through a link at a temp's name,
    // whatever the umask (neon 4df1d0e6 P1).
    fleetd_infra::fs::replace_atomic(path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
    Ok(body)
}

/// The latch as Python writes it: `_presence_empty()` fixes the key order `v, count, owed, owner,
/// owner_cut, done, door`, and `dict.update` never reorders a key that already exists, so every
/// `_presence_stop` / `_turn_door` write keeps that order however many keys it updates. `PyJson`'s
/// object keeps pair order, but `presence_state`'s merge appends unknown keys in FILE order where
/// gen3's sorted `JsonMap` printed them sorted — this re-spelling makes the dump byte-exact
/// (gen3's `presence_py`/`json_to_py`: canonical keys first, the rest sorted, nested objects sorted).
fn presence_py(state: &PyJson) -> PyJson {
    const ORDER: [&str; 7] = ["v", "count", "owed", "owner", "owner_cut", "done", "door"];
    let PyJson::Object(pairs) = state else { return state.clone() };
    let mut out: Vec<(String, PyJson)> = Vec::with_capacity(pairs.len());
    for key in ORDER {
        if let Some((_, v)) = pairs.iter().find(|(k, _)| k == key) {
            out.push((key.to_string(), py_sorted(v)));
        }
    }
    let mut rest: Vec<&(String, PyJson)> = pairs.iter().filter(|(k, _)| !ORDER.contains(&k.as_str())).collect();
    rest.sort_by(|a, b| a.0.cmp(&b.0));
    for (k, v) in rest {
        out.push((k.clone(), py_sorted(v)));
    }
    PyJson::Object(out)
}

/// gen3 `json_to_py`: a nested object's keys sorted (its `JsonMap` was a `BTreeMap`), arrays in
/// order, scalars as they stand.
fn py_sorted(v: &PyJson) -> PyJson {
    match v {
        PyJson::Object(pairs) => {
            let mut pairs = pairs.clone();
            pairs.sort_by(|a, b| a.0.cmp(&b.0));
            PyJson::Object(pairs.into_iter().map(|(k, x)| (k, py_sorted(&x))).collect())
        }
        PyJson::Array(items) => PyJson::Array(items.iter().map(py_sorted).collect()),
        other => other.clone(),
    }
}
