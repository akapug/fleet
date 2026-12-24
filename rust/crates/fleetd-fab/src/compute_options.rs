
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

const SOURCE_ENV_KEYS: &[&str] = &["dir", "sha", "tree", "guard", "blob", "sha256"];

fn err(msg: impl Into<String>) -> ComputeOptionsError { ComputeOptionsError::new(msg) }
fn obj_str<'a>(m: &'a Map<String, Value>, k: &str) -> Option<&'a str> { m.get(k).and_then(Value::as_str) }
fn exact_keys(m: &Map<String, Value>, keys: &[&str]) -> bool { m.len() == keys.len() && keys.iter().all(|k| m.contains_key(*k)) }

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ComputeOptionsError(pub String);

impl ComputeOptionsError {
    pub fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for ComputeOptionsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ComputeOptionsError {}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceSpec {
    pub commit: String,
    pub tree: String,
    pub guard: Option<String>,
    pub env: BTreeMap<String, String>,
}

fn is_shell_var_name(s: &str) -> bool {
    let b = s.as_bytes();
    !b.is_empty() && (b[0].is_ascii_alphabetic() || b[0] == b'_') && b[1..].iter().all(|c| c.is_ascii_alphanumeric() || *c == b'_')
}

/// Validate a closed source descriptor (`computeoptions.source_spec`).
pub fn validate_source_spec(doc: &Value) -> Result<SourceSpec, ComputeOptionsError> {
    const ENV_ERR: &str = "source.env needs six distinct shell variable names";
    let map = doc.as_object().filter(|m| exact_keys(m, &["commit", "tree", "guard", "env"])).ok_or_else(|| err("source needs commit, tree, guard and env"))?;
    let commit = obj_str(map, "commit").filter(|s| fleetd_infra::crypto::is_lower_hex(s, 40)).ok_or_else(|| err("source.commit needs full lowercase 40-hex"))?.to_owned();
    let tree = obj_str(map, "tree").filter(|s| fleetd_infra::crypto::is_lower_hex(s, 40)).ok_or_else(|| err("source.tree needs full lowercase 40-hex"))?.to_owned();
    let guard = match map.get("guard") {
        Some(Value::Null) => None,
        Some(Value::String(g)) if !g.is_empty() && !g.starts_with('/') && !g.split('/').any(|p| matches!(p, "" | "." | "..")) => Some(g.clone()),
        _ => return Err(err("source.guard must be a source-relative file")),
    };
    let env_map = map.get("env").and_then(Value::as_object).filter(|m| m.len() == SOURCE_ENV_KEYS.len()).ok_or_else(|| err(ENV_ERR))?;
    let (mut env, mut seen_vals) = (BTreeMap::new(), BTreeSet::new());
    for &key in SOURCE_ENV_KEYS {
        let val = obj_str(env_map, key).filter(|s| is_shell_var_name(s)).ok_or_else(|| err(ENV_ERR))?;
        if !seen_vals.insert(val) { return Err(err(ENV_ERR)); }
        env.insert(key.to_owned(), val.to_owned());
    }
    Ok(SourceSpec { commit, tree, guard, env })
}
