//! Whether this box uses Orca at all. Orca's own passes (its usage reader, its keystroke probe) rest where it does not:
//! on a tmux or herdr box they only fail, every few minutes, for a program that is not there.

use serde_json::Value;
use std::path::{Path, PathBuf};

/// A pane host's kind is the part before its node (`tmux@node-a`); an empty word is Orca, the shipped default.
fn is_orca(host: &str) -> bool {
    host.is_empty() || host.split('@').next() == Some("orca")
}

/// The one folder the seat records are in: `front` (`planner.front_seats_dir`) where it stands under `root`, else `seats`
/// (`planner.seats_dir`). The capacity reading asks here too, so both look at the same seats.
pub fn register_dir(root: &Path, front: &str, seats: &str) -> PathBuf {
    let front = (!front.is_empty()).then(|| root.join(front)).filter(|d| d.is_dir());
    front.unwrap_or_else(|| root.join(seats))
}

/// True when `seats.pane_host` is Orca or any standing seat's own record is: a record may name another host than the
/// setting, and that seat must not lose its passes. What does not read counts as Orca, so a pass never rests by mistake.
pub fn orca_used(state_root: &Path) -> bool {
    let set = crate::settings::file_values(state_root);
    let word = |key: &str, unset: &'static str| set.get(key).and_then(Value::as_str).unwrap_or(unset).to_owned();
    if is_orca(word("seats.pane_host", "").trim()) {
        return true;
    }
    let dir = match std::fs::read_dir(register_dir(state_root, &word("planner.front_seats_dir", "fleetd-front/seats"), &word("planner.seats_dir", "seats"))) {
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

#[cfg(test)]
mod tests {
    use super::orca_used;

    // danger: stuck: Orca's passes rest for good, and say nothing, while a seat stands in Orca.
    #[test]
    fn a_seat_in_orca_is_found_in_the_folder_the_setting_names() {
        let root = std::env::temp_dir().join(format!("bones-panehost-{}", std::process::id()));
        std::fs::create_dir_all(root.join("elsewhere")).unwrap();
        std::fs::write(root.join("settings.json"), r#"{"seats.pane_host": "tmux", "planner.front_seats_dir": "elsewhere"}"#).unwrap();
        assert!(!orca_used(&root), "no seat stands in Orca");
        std::fs::write(root.join("elsewhere/seat-a.json"), r#"{"seat": "seat-a", "pane_host": "orca"}"#).unwrap();
        assert!(orca_used(&root), "seat-a stands in Orca");
        std::fs::remove_dir_all(&root).unwrap();
    }
}
