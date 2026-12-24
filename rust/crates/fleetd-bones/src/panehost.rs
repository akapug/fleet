//! Whether this box uses Orca at all. Orca's own passes (its usage reader, its keystroke probe) rest where it does not:
//! on a tmux or herdr box they only fail, every few minutes, for a program that is not there.

use serde_json::Value;
use std::path::Path;

/// A pane host's kind is the part before its node (`tmux@node-a`); an empty word is Orca, the shipped default.
fn is_orca(host: &str) -> bool {
    host.is_empty() || host.split('@').next() == Some("orca")
}

/// True when `seats.pane_host` is Orca or any standing seat's own record is: a record may name another host than the
/// setting, and that seat must not lose its passes. What does not read counts as Orca, so a pass never rests by mistake.
pub fn orca_used(state_root: &Path) -> bool {
    let word = crate::settings::file_values(state_root).get("seats.pane_host").and_then(Value::as_str).unwrap_or_default().to_owned();
    if is_orca(word.trim()) {
        return true;
    }
    let dir = match std::fs::read_dir(state_root.join("fleetd-front/seats")) {
        Ok(dir) => dir,
        Err(e) => return e.kind() != std::io::ErrorKind::NotFound,
    };
    dir.flatten().map(|entry| entry.path()).filter(|path| path.extension().is_some_and(|x| x == "json")).any(|path| {
        // fail-open-allow: a record that does not read counts as Orca, so the passes run on as they do today.
        let Some(record) = std::fs::read(&path).ok().and_then(|bytes| fleetd_infra::json::decode::<Value>(&bytes).ok()) else {
            return true;
        };
        let stopped = record.get("desired_down").is_some_and(|v| !v.is_null());
        !stopped && record.get("pane_host").and_then(Value::as_str).is_some_and(|host| !host.is_empty() && is_orca(host))
    })
}
