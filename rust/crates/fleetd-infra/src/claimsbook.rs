//! Where the custody book is: the one lease ledger `fab work claim` writes (fleetd-tasks custody.rs), for every reader of it.
use crate::filecache::{hold_newest, settled_file, touch, FileStamp};
use serde_json::{Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

const PLACE_CACHE_CAP: usize = 16;

/// The book's place as a settings document names it, each path beneath the global dir.
#[derive(Clone)]
pub struct Place {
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
    if mode == "shared" && file != shared {
        return Err(format!(
            "custody.claims_file {file:?} moves the book off the shared one, which only custody.mode \
             \"standalone\" may do; set custody.mode standalone on a root with no shared writer, or unset custody.claims_file"
        ));
    }
    Ok(Place { chat_dir, file, mode })
}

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

type PlaceEntry = (PathBuf, FileStamp, Place);

static PLACE_CACHE: OnceLock<Mutex<Vec<PlaceEntry>>> = OnceLock::new();

fn place_cache() -> &'static Mutex<Vec<PlaceEntry>> {
    PLACE_CACHE.get_or_init(|| {
        crate::heap::register(|| Some(vec![place_cache_census()]));
        Mutex::new(Vec::new())
    })
}

fn place_cache_census() -> crate::heap::Reading {
    let r = crate::heap::Reading::new(
        "infra.claimsbook.place_cache",
        "claimsbook.rs:PLACE_CACHE",
        "PLACE_CACHE_CAP (16) settled settings.json claimsbook place cache",
    )
    .bound(PLACE_CACHE_CAP);
    let Some(cache) = PLACE_CACHE.get() else {
        return r.entries(0).bytes(0);
    };
    r.read(cache, |r, held| {
        let bytes: usize = held
            .capacity()
            .saturating_mul(std::mem::size_of::<PlaceEntry>())
            .saturating_add(
                held.iter()
                    .map(|(p, _, pl)| p.as_os_str().len() + pl.chat_dir.len() + pl.file.len() + pl.mode.len())
                    .sum::<usize>(),
            );
        r.entries(held.len()).bytes(bytes as u64)
    })
}

/// The book under the global dir `root`. No settings file is the default place; one that does not read is an Err, never a
/// guess, so its caller answers UNKNOWN and not "no claims".
pub fn path(root: &Path) -> Result<PathBuf, String> {
    let settings = root.join("settings.json");
    let stat = settled_file(&settings);
    if let Some((stamp, true)) = stat {
        if let Ok(mut held) = place_cache().lock() {
            if let Some(pos) = held.iter().position(|(p, s, _)| p == &settings && *s == stamp) {
                let p = held[pos].2.clone();
                touch(&mut held, pos);
                drop(held);
                one_book(root, &p.chat_dir, &p.file)?;
                return Ok(root.join(p.file));
            }
        }
    }
    let values: Map<String, Value> = match crate::fs::read_regular(&settings) {
        Ok(bytes) => crate::json::decode(&bytes).map_err(|e| format!("{}: {e}", settings.display()))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Map::new(),
        Err(e) => return Err(format!("{}: {e}", settings.display())),
    };
    let p = place(&values)?;
    if let Some((stamp, true)) = stat {
        if FileStamp::of_file(&settings) == Some(stamp) {
            if let Ok(mut held) = place_cache().lock() {
                hold_newest(&mut held, PLACE_CACHE_CAP, (settings, stamp, p.clone()), |a, b| a.0 == b.0);
            }
        }
    }
    one_book(root, &p.chat_dir, &p.file)?;
    Ok(root.join(p.file))
}

/// Whether a row of the book is a live grant at `now` (epoch seconds): its wall-clock `exp_wall` is ahead, and nothing else.
pub fn live(grant: &Value, now: f64) -> bool {
    grant.get("exp_wall").and_then(Value::as_f64).is_some_and(|end| end > now)
}

/// The checkouts the book holds a lane in, ended leases with the rest, sorted, each once. A lease names its repository's common
/// git directory, so the checkout is the folder it stands in. No book names none.
pub fn repositories(root: &Path) -> Result<Vec<PathBuf>, String> {
    let book = path(root)?;
    let raw = match crate::filecache::read_bounded(&book, 16 << 20) {
        Ok(raw) => raw,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{}: {e}", book.display())),
    };
    let doc: Map<String, Value> = serde_json::from_slice(&raw).map_err(|e| format!("{}: {e}", book.display()))?;
    let tops: std::collections::BTreeSet<PathBuf> = doc.values().filter_map(|row| row.get("repo")?.as_str()?.strip_suffix("/.git")).map(PathBuf::from).collect();
    Ok(tops.into_iter().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The default, a moved chat folder, and a standalone file each name one path; what would leave the root, a second book
    /// and a settings file that does not read are each an Err, so a reader says UNKNOWN.
    #[test]
    fn the_book_is_where_the_settings_put_it_or_an_error() {
        let root = std::env::temp_dir().join(format!("fleet-claimsbook-{}", std::process::id()));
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

    /// danger: stuck: claimsbook::path re-reads the ~144 KiB settings.json uncached on every width-note, lead-hand, capacity-board, chat_read, and custody call
    #[cfg(target_os = "linux")]
    #[test]
    fn path_caches_settled_settings_and_still_checks_one_book() {
        let root = std::env::temp_dir().join(format!(
            "fleet-claimsbook-cache-{}-{}",
            std::process::id(),
            crate::time::unix_now_ns().unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("chat")).unwrap();
        let pad = "p".repeat(180_000);
        let doc = serde_json::to_vec(&json!({
            "custody.claims_file": "own.json",
            "custody.mode": "standalone",
            "_pad": pad,
        }))
        .unwrap();
        std::fs::write(root.join("settings.json"), &doc).unwrap();
        let _clock = crate::time::advance_test_clock(std::time::Duration::from_secs(5));

        assert_eq!(path(&root).unwrap(), root.join("own.json"));
        let r0 = crate::proc::thread_read_bytes().expect("rchar");
        assert_eq!(path(&root).unwrap(), root.join("own.json"));
        let delta = crate::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            delta < 4096,
            "warm claimsbook::path over settled {}-byte settings.json read {delta} B (expected < 4 KiB)",
            doc.len()
        );
        // one_book must still run on cache hit when the shared book appears after settings.json was cached.
        std::fs::write(root.join("chat/.claims.json"), "{}").unwrap();
        assert!(path(&root).is_err(), "one_book must refuse when chat/.claims.json appears");
        let _ = std::fs::remove_dir_all(&root);
    }
}
