//! Agreement settings (`agreement.json`).

use crate::error::{ChatError, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeSet;
use std::io;
use std::path::Path;

pub const SETTINGS_FILE: &str = "agreement.json";
const KNOWN_SETTINGS: [&str; 9] = [
    "project", "repo", "min_seats", "client_root", "fabc",
    "publish_timeout_s", "publish_wait_s", "publish_attempts", "publish_final_refusals",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgreementSettings {
    pub project: Option<String>, pub repo: Option<String>, pub min_seats: usize,
}

impl Default for AgreementSettings {
    fn default() -> Self { Self { project: None, repo: None, min_seats: 2 } }
}

fn opt_s(map: &Map<String, Value>, k: &str, def: Option<String>) -> Result<Option<String>> {
    match map.get(k) {
        None => Ok(def),
        Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: {k} must be a string or null"))),
    }
}

/// Read `<root>/agreement.json` via `filecache::read_bounded`, refusing unknown setting names.
pub fn load_settings(root: &Path) -> Result<AgreementSettings> {
    let bytes = match fleetd_infra::filecache::read_bounded(&root.join(SETTINGS_FILE), 1 << 20) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(AgreementSettings::default()),
        Err(e) => return Err(ChatError::Io(e)),
    };
    let doc: Value = serde_json::from_slice(&bytes)?;
    let map = doc.as_object().ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: must be a JSON object")))?;
    let known: BTreeSet<&str> = KNOWN_SETTINGS.into_iter().collect();
    let mut unknown: Vec<&str> = map.keys().map(String::as_str).filter(|k| !known.contains(k)).collect();
    unknown.sort_unstable();
    if let Some(bad) = unknown.first() { return Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: unknown setting {bad}"))); }
    let def = AgreementSettings::default();
    let min_seats = match map.get("min_seats") {
        None => def.min_seats,
        Some(Value::Number(n)) => n.as_u64().and_then(|u| usize::try_from(u).ok()).ok_or_else(|| ChatError::InvalidInput(format!("{SETTINGS_FILE}: min_seats must be a non-negative integer")))?,
        Some(_) => return Err(ChatError::InvalidInput(format!("{SETTINGS_FILE}: min_seats must be an integer"))),
    };
    Ok(AgreementSettings { project: opt_s(map, "project", def.project)?, repo: opt_s(map, "repo", def.repo)?, min_seats })
}
