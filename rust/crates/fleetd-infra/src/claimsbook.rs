//! Where the custody book is: the one lease ledger `fab work claim` writes (fleetd-tasks custody.rs), for every reader of it.
//!
//! gen3 kept one chat folder and every reader joined its own `.claims.json` literal to it. gen5 has two folders of that
//! name (`<global>/chat` and the front's own `<state root>/chat`) and the book is in the first, so a reader that joins a
//! literal to the folder it was handed reads an absent file and says "no live claims" over live leases. Every reader asks
//! here, with the fleet's global dir, and none names the file.
//!
//! The book is `custody.claims_file` beneath the global dir, by default gen3's own `<fleetd.chat_dir>/.claims.json`
//! (fabd/workclaims.py `ClaimOwner`), so a lane either client claims is held for the other.
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};

/// The book's place as a settings document names it, each path beneath the global dir.
pub struct Place {
    /// `fleetd.chat_dir`; an override that would leave the root reads as the default (gen3 fleetd/defaults.d/fleetd.json).
    pub chat_dir: String,
    /// `custody.claims_file`.
    pub file: String,
    /// `custody.mode`: "shared" or "standalone".
    pub mode: String,
}

fn text(v: &Map<String, Value>, key: &str, default: &str) -> Result<String, String> {
    match v.get(key) {
        None => Ok(default.to_owned()),
        Some(Value::String(s)) => Ok(s.trim().to_owned()),
        Some(_) => Err(format!("{key} wants text")),
    }
}

/// gen3's one book for a chat folder.
fn shared(chat_dir: &str) -> String { format!("{}/.claims.json", chat_dir.trim_end_matches('/')) }

/// The place `values` (a settings.json document) names, or why it names none.
pub fn place(values: &Map<String, Value>) -> Result<Place, String> {
    let chat_dir = text(values, "fleetd.chat_dir", "chat")?;
    let chat_dir = if chat_dir.is_empty() || chat_dir.starts_with('/') || chat_dir.split('/').any(|p| p == "..") { "chat".to_owned() } else { chat_dir };
    let shared = shared(&chat_dir);
    // A path beneath the state root, never out of it.
    let file = text(values, "custody.claims_file", &shared)?;
    if file.starts_with('/') || file.contains('\0') || file.split('/').any(|p| p.is_empty() || p == "." || p == "..") {
        return Err("custody.claims_file names a file beneath the state root".into());
    }
    let mode = text(values, "custody.mode", "shared")?;
    if mode != "shared" && mode != "standalone" {
        return Err(format!("setting custody.mode: \"shared\" or \"standalone\" (got {mode:?})"));
    }
    // Moving the book is a standalone root's act only (fleet-codex 5b3f9c3e): a shared root that names another book
    // would hold leases gen3 never reads, so the override is refused at the config boundary, before any book exists.
    if mode == "shared" && file != shared {
        return Err(format!(
            "custody.claims_file {file:?} moves the book off the shared one, which only custody.mode \
             \"standalone\" may do; set custody.mode standalone on a root with no shared writer, or unset custody.claims_file"
        ));
    }
    Ok(Place { chat_dir, file, mode })
}

/// Refuses a `file` that is a second book beside gen3's. A declared standalone root that still holds gen3's book is not
/// standalone: two books would split custody. A stat that fails for any reason but absence is no evidence either way, so it
/// refuses too. Asked on every read, since the book can appear after settings.json was last read.
pub fn one_book(root: &Path, chat_dir: &str, file: &str) -> Result<(), String> {
    let shared = shared(chat_dir);
    if file == shared { return Ok(()); }
    match std::fs::symlink_metadata(root.join(&shared)) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => Err(format!(
            "custody.claims_file {} opens a second book beside {shared}, the shared book, which is in use \
             here; custody.mode standalone is for a root with no shared writer: unset both, or move {shared} away \
             first",
            crate::text::repr(file)
        )),
        Err(e) => Err(format!("custody.claims_file: cannot tell whether the shared book {shared} is in use: {e}")),
    }
}

/// The book under the global dir `root`, as `values` (its settings document, already read) names it.
pub fn path_in(root: &Path, values: &Map<String, Value>) -> Result<PathBuf, String> {
    let place = place(values)?;
    one_book(root, &place.chat_dir, &place.file)?;
    Ok(root.join(place.file))
}

/// The book under the global dir `root`. No settings file is the default place; one that does not read is an Err, never a
/// guess, so its caller answers UNKNOWN and not "no claims".
pub fn path(root: &Path) -> Result<PathBuf, String> {
    let settings = root.join("settings.json");
    let values: Map<String, Value> = match crate::fs::read_regular(&settings) {
        Ok(bytes) => crate::json::decode(&bytes).map_err(|e| format!("{}: {e}", settings.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(format!("{}: {e}", settings.display())),
    };
    path_in(root, &values)
}

/// Whether a row of the book is a live grant at `now` (epoch seconds): its wall-clock `exp_wall` is ahead, and nothing else.
/// gen3's `exp_mono` beside it is a boot-scoped reading; after a reboot it keeps a lapsed grant alive for as long as the
/// old boot had run.
pub fn live(grant: &Value, now: f64) -> bool {
    grant.get("exp_wall").and_then(Value::as_f64).is_some_and(|end| end > now)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The default, a moved chat folder, and a standalone file each name one path; what would leave the root, a second book
    /// and a settings file that does not read are each an Err, so a reader says UNKNOWN.
    #[test]
    fn the_book_is_where_the_settings_put_it_or_an_error() {
        let root = std::env::temp_dir().join(format!("gen5-claimsbook-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let at = |doc: &str| {
            std::fs::write(root.join("settings.json"), doc).unwrap();
            path(&root).map(|p| p.strip_prefix(&root).unwrap().to_string_lossy().into_owned())
        };
        assert_eq!(path(&root).unwrap(), root.join("chat/.claims.json"), "no settings file");
        assert_eq!(at("{}").unwrap(), "chat/.claims.json");
        assert_eq!(at(r#"{"fleetd.chat_dir": "talk/"}"#).unwrap(), "talk/.claims.json");
        assert_eq!(at(r#"{"fleetd.chat_dir": "/dev/shm/x"}"#).unwrap(), "chat/.claims.json");
        let standalone = r#"{"custody.claims_file": "own.json", "custody.mode": "standalone"}"#;
        assert_eq!(at(standalone).unwrap(), "own.json");
        std::fs::write(root.join("chat/.claims.json"), "{}").unwrap();
        for bad in [standalone, r#"{"custody.claims_file": "own.json"}"#, r#"{"custody.claims_file": "../evil.json"}"#, "{not json"] {
            assert!(at(bad).is_err(), "{bad}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_grant_is_live_by_its_wall_clock_alone() {
        assert!(live(&json!({"exp_wall": 11.0}), 10.0));
        assert!(!live(&json!({"exp_wall": 9.0, "exp_mono": 1e12}), 10.0), "a boot-scoped end is not asked");
        assert!(!live(&json!({"exp_mono": 1e12}), 10.0) && !live(&json!(7), 10.0));
    }
}
