//! The durable home of a service-wide `config.set`: fabd's own policy file, `<state root>/fabd.json`, which every start reads (daemon::load_fab_config).
//!
//! - the key goes where a start reads it last (the top level when the file sets it there, else `policy`), and the
//!   whole new file is read once by the start's own parser (daemon::apply_settings_doc) before anything is written, so
//!   a value the next start would refuse is refused now and fabd always starts;
//! - the file before the change is kept as `fabd.json.bak`, then the new file is renamed in (temp + rename), keeping
//!   the file's mode; a file that can't be read or written refuses the config.set and the live value stays as it was;
//! - one row in the fab settings ledger (`<fab home>/_global/settings-changes.jsonl`, set by `fabd serve`), which
//!   `fleet settings history` merges: who, why, old and new. A row that can't be written puts the old file back and
//!   refuses.
//!
//! - config.set {key, value: null} takes the key out of the file, and the running fabd reads its default;
//!
//! A key the fab node door owns (fabd_node::door_setting) is never written here: the door writes it from its fleet
//! setting at each pass, so config.set refuses it and names that setting.

use crate::{FabConfig, FabError, DEFAULT_CONFIG_FILE_NAME};
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use serde_json::{json, Map, Value};
use std::io::{ErrorKind, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

/// The copy of the policy file before the last config.set wrote it.
pub const BACKUP_FILE_NAME: &str = "fabd.json.bak";
/// The fab settings ledger under a fab home, as the settings products name it (fleetd-store settings::products CHANGES).
pub const LEDGER_REL: &str = "_global/settings-changes.jsonl";

/// fabd's policy file under its state root.
pub fn path(cfg: &FabConfig) -> PathBuf { cfg.data_dir.join(DEFAULT_CONFIG_FILE_NAME) }

/// A policy file as read: its bytes (None: no file yet), its top-level object and its mode.
struct Read { raw: Option<Vec<u8>>, doc: Map<String, Value>, mode: u32 }

fn read_doc(path: &Path) -> Result<Read, String> {
    match read_regular(path) {
        Ok(raw) => {
            let doc: Value = fleetd_infra::json::decode(&raw).map_err(|e| format!("{}: {e}", path.display()))?;
            let doc = doc.as_object().cloned().ok_or_else(|| format!("{}: not a JSON object", path.display()))?;
            let mode = std::fs::symlink_metadata(path).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600);
            Ok(Read { raw: Some(raw), doc, mode })
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Read { raw: None, doc: Map::new(), mode: 0o600 }),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// Whether `key` is written at the file's top level (a start applies the top level after `policy`, so a key set there
/// wins), else in `policy`.
fn at_top(doc: &Map<String, Value>, key: &str) -> bool { !matches!(key, "policy" | "service") && doc.contains_key(key) }

fn held(doc: &Map<String, Value>, key: &str) -> Option<Value> {
    if at_top(doc, key) { return doc.get(key).cloned(); }
    doc.get("policy")
        .and_then(|p| p.get(key))
        .or_else(|| doc.get("service").and_then(|s| s.get(key)))
        .cloned()
}

/// Read the value the policy file (and any `--settings` overlay, which a start applies over `fabd.json`) holds for
/// `key`, together with the exact file path it came from. `Ok(None)` means no file sets `key` (or the policy file
/// does not exist yet); `Err` means a file exists and could not be read or parsed — callers must report that error
/// and never fall back to printing the shipped default as the value in force.
pub fn read_value_with_file(cfg: &FabConfig, key: &str) -> Result<Option<(Value, PathBuf)>, String> {
    if let Some(overlay) = cfg.settings_overlay.as_deref() {
        let doc = read_doc(overlay)?.doc;
        if let Some(v) = held(&doc, key) {
            return Ok(Some((v, overlay.to_path_buf())));
        }
    }
    let file = path(cfg);
    let doc = read_doc(&file)?.doc;
    Ok(held(&doc, key).map(|v| (v, file)))
}

/// The value the policy file holds for `key`, as the next start reads it (None: unset, or the file does not read).
pub fn value(cfg: &FabConfig, key: &str) -> Option<Value> {
    read_value_with_file(cfg, key).ok().flatten().map(|(v, _)| v)
}

/// What one durable write did: the file's value before it, the file written, and the ledger row's file (None: none set).
#[derive(Debug, Clone)]
pub struct Written { pub old: Option<Value>, pub file: PathBuf, pub ledger: Option<PathBuf> }

/// Write `key` = `value` into fabd's policy file and its ledger row (`who`, `why`, `live_old`: the value in force
/// before, when the live settings held one). None takes the key out wherever the file holds it, so the next start runs
/// its default. Err leaves the file as it was: BadRequest for a value the file may not hold, Internal for a file or
/// ledger that does not read or write.
pub fn write(cfg: &FabConfig, key: &str, value: Option<&Value>, who: &str, why: &str, live_old: Option<&Value>) -> Result<Written, FabError> {
    let io = |e: String| FabError::internal(format!("config.set {key}: fabd's policy file was not written, nothing changed: {e}"));
    if let Some(overlay) = cfg.settings_overlay.as_deref() {
        let doc = read_doc(overlay).map_err(io)?.doc;
        let named = held(&doc, key).is_some() || doc.get("service").and_then(|s| s.get(key)).is_some();
        if named {
            return Err(FabError::bad_request(format!("{key} is set in fabd's --settings file {}, which a start reads over fabd.json: change it there", overlay.display())));
        }
    }
    if crate::site_settings::takes(key) && crate::site_settings::read(cfg).is_ok_and(|held| held.contains_key(key)) {
        return Err(FabError::bad_request(format!("{key} is set in the fab settings, which fabd reads over fabd.json: `fab settings set {key} ...` changes it there, `fab settings revert {key}` hands it back")));
    }
    let file = path(cfg);
    let Read { raw, mut doc, mode } = read_doc(&file).map_err(io)?;
    let old = held(&doc, key);
    match value {
        None => {
            if key.contains('.') { doc.remove(key); }
            for part in ["service", "policy"] {
                if let Some(part) = doc.get_mut(part).and_then(Value::as_object_mut) { part.remove(key); }
            }
        }
        Some(value) if at_top(&doc, key) => { doc.insert(key.to_owned(), value.clone()); }
        Some(value) => {
            let policy = doc.entry("policy").or_insert_with(|| Value::Object(Map::new()));
            let policy = policy.as_object_mut().ok_or_else(|| io(format!("{}: policy is not a JSON object", file.display())))?;
            policy.insert(key.to_owned(), value.clone());
        }
    }
    let next = Value::Object(doc);
    let mut probe = FabConfig::for_dir(&cfg.data_dir);
    crate::daemon::apply_settings_doc(&mut probe, &next)
        .map_err(|e| FabError::bad_request(format!("config.set {key}: fabd's next start would refuse {} with it, so nothing changed: {e}", file.display())))?;
    let text = crate::fabd_node::pretty_canonical_json(&next, "fabd.json").map_err(io)?;
    let opts = ReplaceOptions { mode };
    if let Some(raw) = raw.as_deref() {
        let bak = cfg.data_dir.join(BACKUP_FILE_NAME);
        replace_atomic(&bak, raw, opts).map_err(|e| io(format!("keeping {}: {e}", bak.display())))?;
    }
    replace_atomic(&file, text.as_bytes(), opts).map_err(|e| io(format!("writing {}: {e}", file.display())))?;
    let was = live_old.cloned().or_else(|| old.clone()).unwrap_or(Value::Null);
    if let Some(ledger) = cfg.settings_ledger.as_deref() {
        let row = json!({
            "ts": fleetd_infra::time::epoch_ts(crate::now_ms() as i64 / 1000), "product": "fab", "op": if value.is_some() { "set" } else { "revert" }, "key": key,
            "change": [was, value.cloned().or_else(|| crate::daemon::built_in(key))], "who": who, "why": why, "until": null, "project": null,
            "file": file.display().to_string(),
        });
        if let Err(e) = append_row(ledger, &row) {
            let undo = match raw.as_deref() {
                Some(raw) => replace_atomic(&file, raw, opts).map_err(|e| e.to_string()),
                None => std::fs::remove_file(&file).map_err(|e| e.to_string()),
            };
            return Err(FabError::internal(match undo {
                Ok(()) => format!("config.set {key}: the settings ledger {}: {e}; {} is as it was, nothing changed", ledger.display(), file.display()),
                Err(u) => format!("config.set {key}: the settings ledger {}: {e}; putting {} back failed too: {u} ({BACKUP_FILE_NAME} holds the file before)", ledger.display(), file.display()),
            }));
        }
    }
    Ok(Written { old, file, ledger: cfg.settings_ledger.clone() })
}

/// One line on the ledger: appended, never through a link, synced.
fn append_row(path: &Path, row: &Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() { fleetd_infra::fs::create_private_dirs(parent)?; }
    let mut line = serde_json::to_string(row).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true).mode(0o600);
    let mut f = fleetd_infra::fs::open_no_follow(path, &mut opts, true)?;
    if !f.metadata()?.is_file() { return Err(std::io::Error::new(ErrorKind::InvalidInput, "not a regular file")); }
    f.write_all(line.as_bytes())?;
    f.sync_all()
}
