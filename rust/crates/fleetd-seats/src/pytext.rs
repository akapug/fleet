//! Python's spellings that gen3 printed, one copy for the crate: JSON truthiness and `str`, a string's `repr`, the
//! whitespace collapse and the UTC stamp. Every module that renders a gen3 line asks here.

use serde_json::Value;

/// Python `repr` of a str (fleetd-infra text.rs, the one CPython-exact copy).
pub use fleetd_infra::text::repr as py_repr;

/// Python truthiness of a JSON value (`x or default`), and of one that may be absent: fleetd-infra's one copy.
pub use fleetd_infra::json::{truthy, truthy_opt as py_truthy};

/// Python `str(value)` for the scalars a record holds: `None`, `True`/`False`, a string as itself, a number as JSON
/// spells it (a float keeps its `.0`, as Python's repr does).
pub fn py_str(value: Option<&Value>) -> String {
    match value {
        None | Some(Value::Null) => "None".to_owned(),
        Some(Value::Bool(true)) => "True".to_owned(),
        Some(Value::Bool(false)) => "False".to_owned(),
        Some(Value::String(text)) => text.clone(),
        Some(other) => other.to_string(),
    }
}

/// Python's `text[:n]`, by characters.
pub fn clip(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `" ".join(text.split())`.
pub fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// `time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(epoch))` (`pk.py:98-100`): UTC, whole seconds, kept in fleetd-infra time.rs.
pub use fleetd_infra::time::epoch_ts_f64 as epoch_ts;

/// `os.path.normpath` of a `/`-rooted spelling, on the text alone (no disk read, no link resolved): `.`, empty and
/// doubled separators drop, `..` climbs one part (never past the root). A relative spelling reads from the root.
pub fn normpath(path: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

/// `os.path.normpath(os.path.abspath(path))`: a relative spelling is joined to the working directory first.
pub fn abs_normpath(path: &str) -> String {
    if path.starts_with('/') {
        return normpath(path);
    }
    let cwd = std::env::current_dir().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    normpath(&format!("{cwd}/{path}"))
}

