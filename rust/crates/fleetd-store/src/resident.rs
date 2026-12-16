//! Duty 11 resident job bodies mounted on Duty 5's event-driven clock:
//! - `kernel:tail:settings-duty-<product>` (gen3 `fleetd/bones/live.py:890`, `fleetd/settingsduty.py:410` `decoder`)
//! - `pass:registry-names` (gen3 `fleetd/registrypublish.py:158` `Publisher`)

use crate::registry_read::Registry;
use crate::settings::products::CHANGES;
use fleetd_infra::fs::{read_regular, replace_atomic, ReplaceOptions};
use fleetd_infra::json::{decode, encode};
use fleetd_infra::pyjson::{float_repr, PyJson};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::DirBuilder;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Event type emitted for each duty-carrying `settings-changes.jsonl` row (gen3 `settingsduty.EVENT`).
pub const SETTINGS_DUTY_EVENT: &str = "settings.duty";

/// Job doc for `timer:kernel:tail:settings-duty-<product>`.
pub const SETTINGS_DUTY_DOC: &str =
    "duty-holding settings writes (admitted and refused), as settings.duty";

/// Published file name beside the resident socket (gen3 `registrypublish.FILE`).
pub const REGISTRY_NAMES_FILE: &str = "registry-names.json";

/// Envelope format version (gen3 `registrypublish.FORMAT`).
pub const REGISTRY_NAMES_FORMAT: &str = "fleet-registry-names/1";

/// Job doc for `timer:pass:registry-names`.
pub const REGISTRY_NAMES_DOC: &str =
    "publish merged registry names and folder hints to run/registry-names.json";

/// One decoded `settings.duty` event ready for the bones event bus.
#[derive(Clone, Debug, PartialEq)]
pub struct SettingsDutyEvent {
    pub etype: &'static str,
    pub at: f64,
    pub key: String,
    pub data: Value,
}

/// The `(product, settings-changes.jsonl)` files to tail (gen3 `live.py:894`):
/// always `fleet` under `global`, plus `fab` under `fab_global` when distinct.
pub fn settings_duty_sources(global: &Path, fab_global: Option<&Path>) -> Vec<(&'static str, PathBuf)> {
    let mut out = vec![("fleet", global.join(CHANGES))];
    if let Some(fab) = fab_global.filter(|fg| *fg != global) {
        out.push(("fab", fab.join(CHANGES)));
    }
    out
}

fn py_str(v: &Value) -> String {
    match v {
        Value::Null => "None".into(),
        Value::Bool(true) => "True".into(),
        Value::Bool(false) => "False".into(),
        Value::String(s) => s.clone(),
        Value::Number(n) if n.is_f64() => float_repr(n.as_f64().unwrap_or_default()),
        other => other.to_string(),
    }
}

/// Gen3 `settingsduty.decoder(product)`: one `settings.duty` event per ledger row carrying a
/// `duty` dict with a numeric `at`, keyed by `duty/<product>/<key>/<at>`. Plain, malformed, or
/// incomplete rows return `None` without faulting the tail cursor.
pub fn decode_settings_duty_line(product: &str, line: &str) -> Option<SettingsDutyEvent> {
    if !line.contains("\"duty\"") {
        return None;
    }
    let Ok(Value::Object(row)) = decode::<Value>(line.as_bytes()) else {
        return None;
    };
    let Value::Object(duty) = row.get("duty")? else {
        return None;
    };
    let at_val = duty.get("at")?;
    let at = at_val.as_f64().filter(|f| f.is_finite())?;
    let (old, value) = match row.get("change") {
        Some(Value::Array(arr)) if !arr.is_empty() => (arr[0].clone(), arr[arr.len() - 1].clone()),
        _ => (Value::Null, Value::Null),
    };
    let get = |m: &Map<String, Value>, k: &str| m.get(k).cloned().unwrap_or(Value::Null);
    let key_val = get(&row, "key");
    let key = format!("duty/{product}/{}/{}", py_str(&key_val), py_str(at_val));
    let data = json!({
        "product": product,
        "key": key_val,
        "action": get(&row, "action"),
        "phase": get(&row, "phase"),
        "old": old,
        "value": value,
        "who": get(&row, "who"),
        "duty": get(duty, "duty"),
        "state": get(duty, "state"),
        "holder": get(duty, "holder"),
        "loss": get(duty, "loss"),
        "why": get(duty, "why"),
    });
    Some(SettingsDutyEvent {
        etype: SETTINGS_DUTY_EVENT,
        at,
        key,
        data,
    })
}

/// Result of one `registry-names` publish pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PublishOutcome {
    Changed(u64),
    Unchanged(u64),
}

/// Resident `pass:registry-names` body (gen3 `fleetd/registrypublish.py`): folds the canonical
/// two-source registry (`registry.json` + `registry-authored.json`) and publishes the answer
/// atomically to `<run_dir>/registry-names.json` whenever the payload changes.
pub struct RegistryNamesPass {
    registry: Option<Registry>,
    inputs: Vec<PathBuf>,
    run_dir: PathBuf,
}

static PUBLISH_LOCK: Mutex<()> = Mutex::new(());

impl RegistryNamesPass {
    /// Construct the pass over `<global>/registry.json` and `<fab_global>/registry-authored.json`
    /// (falling back to `global` when no separate fab global dir is configured), publishing into `run_dir`.
    pub fn new(global: &Path, fab_global: Option<&Path>, run_dir: &Path) -> Self {
        let registry_path = global.join("registry.json");
        let authored_path = fab_global.unwrap_or(global).join("registry-authored.json");
        let registry = Registry::new(&registry_path, &authored_path).ok();
        let inputs = vec![registry_path, authored_path];
        Self {
            registry,
            inputs,
            run_dir: run_dir.to_path_buf(),
        }
    }

    /// Files whose changes trigger a republish on the event-driven clock.
    pub fn inputs(&self) -> &[PathBuf] {
        &self.inputs
    }

    /// Run one publish pass: rewrite `run/registry-names.json` only when the payload differs
    /// from the file on disk (bumping `generation`), else leave it untouched.
    pub fn tick(&self) -> Result<PublishOutcome, String> {
        publish_to(self.registry.as_ref(), &self.run_dir)
    }
}

fn rec_owner(key: &str, rec: &PyJson) -> String {
    match rec.get("name") {
        Some(PyJson::Str(s)) if !s.is_empty() => s.clone(),
        _ => key.to_string(),
    }
}

fn basename_stripped(path: &str) -> &str {
    path.trim_end_matches('/').rsplit('/').next().unwrap_or("")
}

fn snapshot_payload(registry: Option<&Registry>) -> Value {
    let Some(reg) = registry else {
        return json!({"error": "the project registry is not configured"});
    };
    let fold = match reg.fold() {
        Ok(f) => f,
        Err(err) => return json!({"error": format!("RegistryUnknown: {err}")}),
    };
    let mut names = BTreeSet::new();
    let mut hints: BTreeMap<String, Vec<String>> = BTreeMap::new();
    if let PyJson::Object(projects) = &fold.projects {
        for (key, rec) in projects {
            let owner = rec_owner(key, rec);
            names.insert(owner.clone());
            if let PyJson::Object(_) = rec {
                if let Some(PyJson::Str(path)) = rec.get("path") {
                    hints
                        .entry(basename_stripped(path).to_string())
                        .or_default()
                        .push(owner);
                }
            }
        }
    }
    for owners in hints.values_mut() {
        owners.sort();
    }
    json!({
        "names": names.into_iter().collect::<Vec<_>>(),
        "hints": hints,
    })
}

fn on_disk(path: &Path) -> (Option<Value>, u64) {
    let Ok(bytes) = read_regular(path) else {
        return (None, 0);
    };
    let Ok(Value::Object(mut doc)) = decode::<Value>(&bytes) else {
        return (None, 0);
    };
    if doc.get("format").and_then(Value::as_str) != Some(REGISTRY_NAMES_FORMAT) {
        return (None, 0);
    }
    let gen = doc
        .get("generation")
        .and_then(Value::as_u64)
        .filter(|&g| g > 0)
        .unwrap_or(0);
    doc.remove("format");
    doc.remove("generation");
    (Some(Value::Object(doc)), gen)
}

fn ensure_dir_0700(dir: &Path) -> std::io::Result<()> {
    match DirBuilder::new().mode(0o700).create(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
            if std::fs::metadata(dir)?.is_dir() {
                Ok(())
            } else {
                Err(e)
            }
        }
        Err(e) => Err(e),
    }
}

fn publish_to(registry: Option<&Registry>, run_dir: &Path) -> Result<PublishOutcome, String> {
    let payload = snapshot_payload(registry);
    let path = run_dir.join(REGISTRY_NAMES_FILE);
    let _guard = PUBLISH_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let (held, gen) = on_disk(&path);
    if held.as_ref() == Some(&payload) && gen > 0 {
        return Ok(PublishOutcome::Unchanged(gen));
    }
    let next_gen = gen + 1;
    let mut doc = Map::new();
    doc.insert("format".into(), Value::from(REGISTRY_NAMES_FORMAT));
    doc.insert("generation".into(), Value::from(next_gen));
    if let Value::Object(fields) = payload {
        for (k, v) in fields {
            doc.insert(k, v);
        }
    }
    let mut bytes = encode(&Value::Object(doc))
        .map_err(|_| format!("{REGISTRY_NAMES_FILE} did not write"))?;
    bytes.push(b'\n');
    ensure_dir_0700(run_dir).map_err(|_| format!("{REGISTRY_NAMES_FILE} did not write"))?;
    replace_atomic(&path, &bytes, ReplaceOptions { mode: 0o600 })
        .map_err(|_| format!("{REGISTRY_NAMES_FILE} did not write"))?;
    Ok(PublishOutcome::Changed(next_gen))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "fleetd-store-res-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn settings_duty_decoder_matches_gen3_contract() {
        // Plain row without "duty" -> None.
        let plain = String::from_utf8(encode(&json!({"key": "a", "change": [1, 2]})).unwrap()).unwrap();
        assert!(decode_settings_duty_line("fleet", &plain).is_none());
        // Malformed JSON carrying "duty" -> None (never faults).
        assert!(decode_settings_duty_line("fleet", r#"{"duty": bad"#).is_none());
        // Non-object duty or non-numeric at -> None.
        let bad_at = String::from_utf8(encode(&json!({"key": "a", "duty": {"at": "nope"}})).unwrap()).unwrap();
        assert!(decode_settings_duty_line("fleet", &bad_at).is_none());
        let bool_at = String::from_utf8(encode(&json!({"key": "a", "duty": {"at": true}})).unwrap()).unwrap();
        assert!(decode_settings_duty_line("fleet", &bool_at).is_none());

        // Valid float timestamp row.
        let row = String::from_utf8(
            encode(&json!({
                "key": "seatconfig.auto_compact_enabled",
                "action": "set",
                "phase": "intent",
                "change": [true, false],
                "who": "test-seat",
                "duty": {
                    "duty": "context-bounded",
                    "state": "held-by",
                    "holder": "compaction.fold_auto",
                    "loss": null,
                    "why": "ok",
                    "at": 1700000100.5
                }
            }))
            .unwrap(),
        )
        .unwrap();
        let ev = decode_settings_duty_line("fleet", &row).expect("valid duty event");
        assert_eq!(ev.etype, "settings.duty");
        assert_eq!(ev.at, 1700000100.5);
        assert_eq!(ev.key, "duty/fleet/seatconfig.auto_compact_enabled/1700000100.5");
        assert_eq!(ev.data["product"], "fleet");
        assert_eq!(ev.data["old"], true);
        assert_eq!(ev.data["value"], false);
        assert_eq!(ev.data["holder"], "compaction.fold_auto");
        assert_eq!(ev.data["loss"], Value::Null);

        // Integer timestamp & empty change array -> old/value null, integer formatting in key.
        let empty_change = String::from_utf8(
            encode(&json!({
                "key": "k",
                "action": "revert",
                "phase": "refused",
                "change": [],
                "duty": {"duty": "d", "state": "refused", "at": 1700000200}
            }))
            .unwrap(),
        )
        .unwrap();
        let ev2 = decode_settings_duty_line("fab", &empty_change).expect("empty change event");
        assert_eq!(ev2.key, "duty/fab/k/1700000200");
        assert_eq!(ev2.data["old"], Value::Null);
        assert_eq!(ev2.data["value"], Value::Null);
        assert_eq!(ev2.data["who"], Value::Null);
    }

    #[test]
    fn settings_duty_sources_deduplicates_when_fab_matches_global() {
        let g = Path::new("/tmp/g");
        let f = Path::new("/tmp/f");
        assert_eq!(
            settings_duty_sources(g, None),
            vec![("fleet", PathBuf::from("/tmp/g/settings-changes.jsonl"))]
        );
        assert_eq!(
            settings_duty_sources(g, Some(g)),
            vec![("fleet", PathBuf::from("/tmp/g/settings-changes.jsonl"))]
        );
        assert_eq!(
            settings_duty_sources(g, Some(f)),
            vec![
                ("fleet", PathBuf::from("/tmp/g/settings-changes.jsonl")),
                ("fab", PathBuf::from("/tmp/f/settings-changes.jsonl")),
            ]
        );
    }

    #[test]
    fn registry_names_pass_publishes_unchanged_and_bumps_and_handles_errors() {
        let root = temp_dir("reg");
        let run = root.join("run");

        // Unconfigured (relative paths -> None registry) publishes the exact gen3 sentence.
        let unconf = RegistryNamesPass::new(Path::new("rel"), None, &run);
        assert_eq!(unconf.tick().unwrap(), PublishOutcome::Changed(1));
        let doc: Value = decode(&fs::read(run.join(REGISTRY_NAMES_FILE)).unwrap()).unwrap();
        assert_eq!(doc["format"], REGISTRY_NAMES_FORMAT);
        assert_eq!(doc["generation"], 1);
        assert_eq!(doc["error"], "the project registry is not configured");

        // Valid two-source fold: names sorted, hints grouped by stripped basename, duplicates kept.
        let reg = root.join("registry.json");
        let auth = root.join("registry-authored.json");
        fs::write(
            &reg,
            encode(&json!({
                "projects": {
                    "acme": {"name": "acme", "path": "/srv/repos/acme"},
                    "beta": {"path": "/srv/repos/acme"},
                    "gamma": {"name": "gamma", "path": "/elsewhere/gamma/"}
                }
            }))
            .unwrap(),
        )
        .unwrap();
        fs::write(&auth, encode(&json!({"projects": {}})).unwrap()).unwrap();

        let pass = RegistryNamesPass::new(&root, None, &run);
        assert_eq!(pass.tick().unwrap(), PublishOutcome::Changed(2));
        let path = run.join(REGISTRY_NAMES_FILE);
        assert_eq!(fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        let doc: Value = decode(&fs::read(&path).unwrap()).unwrap();
        assert_eq!(doc["generation"], 2);
        assert_eq!(doc["names"], json!(["acme", "beta", "gamma"]));
        assert_eq!(doc["hints"]["acme"], json!(["acme", "beta"]));
        assert_eq!(doc["hints"]["gamma"], json!(["gamma"]));

        // Second pass with identical answer keeps generation and reports Unchanged.
        assert_eq!(pass.tick().unwrap(), PublishOutcome::Unchanged(2));

        // Corrupt on-disk format resets generation to 1.
        fs::write(&path, encode(&json!({"format": "other/9", "generation": 99})).unwrap()).unwrap();
        assert_eq!(pass.tick().unwrap(), PublishOutcome::Changed(1));

        // Write failure (run_dir is a file) returns gen3 error message.
        let bad_run = root.join("not-a-dir");
        fs::write(&bad_run, b"x").unwrap();
        let bad_pass = RegistryNamesPass::new(&root, None, &bad_run);
        assert_eq!(
            bad_pass.tick().unwrap_err(),
            "registry-names.json did not write"
        );

        let _ = fs::remove_dir_all(&root);
    }
}
