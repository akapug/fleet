//! The posture files' ONE writer, in Rust: `owner-away` (the away flag), beside the presence-latch spelling the `turn_door` settle advances.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use fleetd_infra::pyjson::{self, PyJson};
use serde_json::Value;

use crate::facts::setting;

type Settings = BTreeMap<String, Value>;

/// `away.LIFT_VERB`: `/back` lifts the flag instead of declaring it.
pub(crate) const LIFT_VERB: &str = "/back";
/// `away.PRESENT` / `away.PRESENCE_OWED`: the two legacy plain-word latch bodies.
const PRESENT: &str = "present";
const PRESENCE_OWED: &str = "owed";

pub(crate) type Outcome = Option<(String, Option<String>)>;

// ------------------------------------------------------------------ paths -----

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

// ------------------------------------------------------------- settings -----

/// The door prefix a typed `/away` is recorded under.
pub(crate) fn prompt_door_prefix(_settings: &Settings) -> String {
    "owner-prompt:".to_string()
}

/// The shipped away prompt verbs `("/away", "/afk", "/back")`.
pub(crate) fn prompt_verbs(_settings: &Settings) -> Vec<String> {
    vec!["/away".to_string(), "/afk".to_string(), "/back".to_string()]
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
/// (via `getpwuid_r` so Linux NSS and macOS Open Directory both resolve). The passwd rung is NOT
/// optional: with the shipped `chat.owner_names=[]` the owner name is the login, and a host whose
/// env carries no USER/LOGNAME (a bare systemd unit, a cron) would otherwise name the declarer
/// "owner" where Python names it by login — a live byte split in the away marker.
pub(crate) fn getuser() -> Option<String> {
    for var in ["LOGNAME", "USER", "LNAME", "USERNAME"] {
        if let Ok(v) = std::env::var(var) {
            if !v.is_empty() {
                return Some(v);
            }
        }
    }
    let uid = fleetd_infra::fs::current_uid();
    fleetd_infra::account::login(uid)
        .ok()
        .flatten()
        .filter(|name| !name.is_empty())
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



// ---------------------------------------------------- presence latch ------

/// `away._presence_empty()`: the latch's zero state, in Python's fixed key order — `_presence_empty()` builds `{"v":1,"count":0,"owed":false,"owner":null,"owner_cut":null, "done":null,"door":null}` and `dict.update` never reorders a key that already exists, so every `_presence_stop` / `_turn_door` write keeps this order however many keys it updates.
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
    fleetd_infra::fs::replace_atomic(path, body.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
    Ok(body)
}

/// The latch as Python writes it: `_presence_empty()` fixes the key order `v, count, owed, owner, owner_cut, done, door`, and `dict.update` never reorders a key that already exists, so every `_presence_stop` / `_turn_door` write keeps that order however many keys it updates.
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn getuser_and_account_login_resolve_without_proc() {
        let user = getuser().expect("getuser must resolve a login");
        assert!(!user.is_empty());
        let uid = fleetd_infra::fs::current_uid();
        let login = fleetd_infra::account::login(uid)
            .expect("getpwuid_r must not fail for current uid")
            .expect("current uid must have a login");
        assert!(!login.is_empty());
    }
}
