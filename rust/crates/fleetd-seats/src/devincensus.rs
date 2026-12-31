//! WHICH STORES. Every seat record the two record dirs hold (`<state root>/seats`, `<global>/.state/seat-archive`)
//! that [`crate::devinstore::store_of`] resolves is one claimant; records resolving to the same `sessions.db`
//! share it. A record's OWN store — its `config_home`'s `devin-cli` folder with no launch-line `XDG_DATA_HOME`
//! override — owns it; seats that only point into another's data home share it. The store's seat lead is the
//! gc step's to resolve from the owning (else first) claimant's record.
//!
//! NAMED. A session id is named when a word matching `[a-z0-9]+(?:-[a-z0-9]+)+` — one hyphen at least — appears
//! in any string value of any JSON record under either dir (the recheck's `walk`: dict values, list items,
//! strings; dict keys are not walked). Dead is `idset - named` with `(now - last_activity_at)/86400 >= idle_days`.

use serde_json::{Map, Value};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::devinstore;

/// The recheck's session-id word: lowercase alphanumerics, at least one hyphen.
const ID_WORD: &str = r"[a-z0-9]+(?:-[a-z0-9]+)+";
/// Seconds in a day, the recheck's `86400`.
const DAY_S: f64 = 86_400.0;

/// One seat record's claim on a store: its name (the record's `seat`, else its file's stem) and the record itself,
/// kept for the lead resolution the gc step runs.
#[derive(Debug, Clone)]
pub struct Claim {
    pub seat: String,
    /// The record's own `devin-cli` store is this one (its `config_home` layout, no `XDG_DATA_HOME` override).
    pub native: bool,
    pub record: Map<String, Value>,
}

/// One Devin store's count.
#[derive(Debug, Clone)]
pub struct StoreCount {
    /// The `sessions.db` path every claimant resolved to (normalized).
    pub path: PathBuf,
    /// `sessions.db` plus its `-wal` and `-shm` sidecars, the store's whole footprint.
    pub bytes: u64,
    /// Rows in `sessions`.
    pub conversations: u64,
    /// Of those, the ids a record names.
    pub named: u64,
    /// Unnamed and idle `idle_days` or more: the recheck's delete set, counted not deleted.
    pub dead: u64,
    /// The dead ids, sorted (the recheck's `dead` list).
    pub dead_ids: Vec<String>,
    /// Every seat record resolving to this store, native owner first.
    pub claims: Vec<Claim>,
}

/// The census over `seats_dir` (the live records) and `archive_dir` (the archived ones) at `now`, a session dead
/// after `idle_days` idle days. Err names the first record or store that did not read — a count that cannot prove
/// its `named` set says so rather than guess (the recheck aborts the same way).
pub fn census(seats_dir: &Path, archive_dir: &Path, idle_days: f64, now: f64) -> Result<Vec<StoreCount>, String> {
    let word = fleetd_infra::regex::python(ID_WORD)?;
    // (normalized store path) -> (display path, claims)
    let mut stores: BTreeMap<String, (PathBuf, Vec<Claim>)> = BTreeMap::new();
    let mut tokens: BTreeSet<String> = BTreeSet::new();
    // The live records dir is the estate's own: absent means nothing to name against, so it is an error. The
    // archive dir is legitimately absent on a fleet that never archived a seat: it then contributes no records.
    for (dir, required) in [(seats_dir, true), (archive_dir, false)] {
        let files = record_files(dir)?;
        if files.is_empty() {
            if required {
                return Err(format!("{} has no .json records", dir.display()));
            }
            continue;
        }
        for file in files {
            let bytes = fleetd_infra::fs::read_regular(&file)
                .map_err(|e| format!("{} did not read ({e})", file.display()))?;
            let text = String::from_utf8(bytes)
                .map_err(|_| format!("{} did not read (not UTF-8)", file.display()))?;
            let doc: Value = serde_json::from_str(&text)
                .map_err(|e| format!("{} did not parse ({e})", file.display()))?;
            walk_strings(&doc, &word, &mut tokens);
            if let Some(record) = doc.as_object() {
                if let Some(store) = devinstore::store_of(record) {
                    let key = crate::pytext::abs_normpath(&store.to_string_lossy());
                    let native = devinstore::native_store(record).is_some_and(|own| {
                        crate::pytext::abs_normpath(&own.to_string_lossy()) == key
                    });
                    let seat = record
                        .get("seat")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned)
                        .unwrap_or_else(|| file.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default());
                    stores.entry(key).or_insert_with(|| (store, Vec::new())).1.push(Claim { seat, native, record: record.clone() });
                }
            }
        }
    }
    let mut out = Vec::with_capacity(stores.len());
    for (_, (path, mut claims)) in stores {
        claims.sort_by_key(|c| (!c.native, c.seat.to_lowercase()));
        // A store no claimant's file holds is not a store yet: a record may name a data home the CLI never made.
        if !path.is_file() {
            continue;
        }
        out.push(count(&path, &claims, &tokens, idle_days, now)?);
    }
    Ok(out)
}

/// The `*.json` files directly inside `dir`, sorted; Err when the dir itself does not read.
pub fn record_files(dir: &Path) -> Result<Vec<PathBuf>, String> {
    let entries = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{} did not read ({e})", dir.display())),
    };
    let mut files: Vec<PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json") && p.is_file())
        .collect();
    files.sort();
    Ok(files)
}

/// The recheck's `walk`: every string value (dict values, list items — never keys) scanned for id words.
pub fn walk_strings(doc: &Value, word: &fleetd_infra::regex::Regex, tokens: &mut BTreeSet<String>) {
    match doc {
        Value::Object(map) => {
            for v in map.values() {
                walk_strings(v, word, tokens);
            }
        }
        Value::Array(items) => {
            for v in items {
                walk_strings(v, word, tokens);
            }
        }
        Value::String(s) => {
            for m in word.find_iter(s) {
                tokens.insert(m.as_str().to_owned());
            }
        }
        _ => {}
    }
}

/// `sessions.db`'s footprint: the file and its `-wal`/`-shm` sidecars (each absent sidecar adds nothing).
fn store_bytes(store: &Path) -> u64 {
    let name = store.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    [store.to_path_buf(), store.with_file_name(format!("{name}-wal")), store.with_file_name(format!("{name}-shm"))]
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .filter(|m| m.is_file())
        .map(|m| m.len())
        .sum()
}

/// One store's count over its `sessions` table, read-only; Err when it does not open or read.
fn count(store: &Path, claims: &[Claim], tokens: &BTreeSet<String>, idle_days: f64, now: f64) -> Result<StoreCount, String> {
    let shown = store.to_string_lossy();
    let con = rusqlite::Connection::open_with_flags(
        store,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|_| format!("{shown} did not open (OperationalError)"))?;
    let _ = con.busy_timeout(devinstore::STORE_BUSY);
    let mut stmt = con
        .prepare("select id, last_activity_at from sessions")
        .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, Option<f64>>(1)?)))
        .map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
    let mut sessions: Vec<(String, f64)> = Vec::new();
    for row in rows {
        let (id, at) = row.map_err(|_| format!("{shown} did not read (DatabaseError)"))?;
        // A NULL last_activity_at never crashed the recheck's schema; read as never-active, the strongest idle.
        sessions.push((id, at.unwrap_or(0.0)));
    }
    let mut dead_ids: Vec<String> = sessions
        .iter()
        .filter(|(id, at)| !tokens.contains(id) && (now - at) / DAY_S >= idle_days)
        .map(|(id, _)| id.clone())
        .collect();
    dead_ids.sort();
    let named = sessions.iter().filter(|(id, _)| tokens.contains(id)).count() as u64;
    Ok(StoreCount {
        path: store.to_path_buf(),
        bytes: store_bytes(store),
        conversations: sessions.len() as u64,
        named,
        dead: dead_ids.len() as u64,
        dead_ids,
        claims: claims.to_vec(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NOW: f64 = 1_800_000_000.0;
    const DAY: f64 = 86_400.0;

    fn write(path: &Path, doc: &Value) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, serde_json::to_string(doc).unwrap()).unwrap();
    }

    fn estate(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!("fleetd-seats-devincensus-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        (root.join("seats"), root.join("archive"), root.join("home"))
    }

    fn store_at(home: &Path) -> PathBuf {
        home.join("devin-cli").join(devinstore::STORE)
    }

    fn make_store(path: &Path, rows: &[(&str, f64)]) {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let con = rusqlite::Connection::open(path).unwrap();
        con.execute_batch("create table sessions (id text, last_activity_at real)").unwrap();
        for (id, at) in rows {
            con.execute("insert into sessions values (?1, ?2)", rusqlite::params![id, at]).unwrap();
        }
    }

    /// The recheck's rule end to end: named by any string under either dir keeps a session; unnamed and idle
    /// `idle_days` is dead; a shared data home is one store with its native owner first.
    #[test]
    fn dead_is_unnamed_and_idle_whatever_record_names_it() {
        let (seats, archive, home) = estate("rule");
        let store = store_at(&home);
        write(&seats.join("owner-seat.json"), &json!({
            "seat": "owner-seat", "cli": "devin", "harness": "vendor-cli",
            "config_home": home.join("devin-cli/config").to_string_lossy(),
            "session": "live-one",
            "notes": ["see pitch-bottom-fold-a041ea for the fold"],
        }));
        write(&seats.join("sharer-seat.json"), &json!({
            "seat": "sharer-seat", "cli": "devin", "harness": "vendor-cli",
            "config_home": home.join("sharer/devin-cli/config").to_string_lossy(),
            "agent_cmd": format!("exec env XDG_DATA_HOME={} devin", home.join("devin-cli").display()),
        }));
        write(&archive.join("old-seat.json"), &json!({
            "seat": "old-seat", "session": "named-old", "because": "archived with lying-flute still warm",
        }));
        make_store(&store, &[
            ("live-one", NOW - 1.0 * DAY),
            ("named-old", NOW - 30.0 * DAY),
            ("fresh-unnamed", NOW - 2.0 * DAY),
            ("dead-one", NOW - 8.0 * DAY),
            ("dead-two", NOW - 400.0 * DAY),
        ]);
        let got = census(&seats, &archive, 7.0, NOW).unwrap();
        assert_eq!(got.len(), 1, "one data home is one store: {got:?}");
        let c = &got[0];
        assert_eq!(c.path, store);
        assert_eq!(c.conversations, 5);
        // live-one and named-old are session ids a record names; pitch-bottom-fold-a041ea and lying-flute are id
        // words too but name no session here, so they keep nothing.
        assert_eq!(c.named, 2, "{c:?}");
        assert_eq!(c.dead, 2);
        assert_eq!(c.dead_ids, vec!["dead-one".to_string(), "dead-two".to_string()]);
        assert!(c.bytes >= std::fs::metadata(&store).unwrap().len());
        assert_eq!(c.claims.len(), 2);
        assert!(c.claims[0].native && c.claims[0].seat == "owner-seat", "the native owner sorts first");
        assert!(!c.claims[1].native && c.claims[1].seat == "sharer-seat");
        let _ = std::fs::remove_dir_all(seats.parent().unwrap());
    }

    /// A store no live file holds is not counted; a record naming a data home the CLI never made claims nothing.
    #[test]
    fn a_store_without_a_file_is_not_a_store() {
        let (seats, archive, home) = estate("absent");
        write(&seats.join("ghost.json"), &json!({
            "seat": "ghost", "cli": "devin", "harness": "vendor-cli",
            "config_home": home.join("never/devin-cli/config").to_string_lossy(),
        }));
        write(&archive.join("old.json"), &json!({"seat": "old"}));
        assert!(census(&seats, &archive, 7.0, NOW).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(seats.parent().unwrap());
    }

    /// A record that does not parse, or a store that does not read, is an error that names it — never a zero count.
    #[test]
    fn an_unreadable_record_or_store_says_so() {
        let (seats, archive, home) = estate("unread");
        std::fs::create_dir_all(&seats).unwrap();
        std::fs::create_dir_all(&archive).unwrap();
        std::fs::write(seats.join("bad.json"), "{not json").unwrap();
        std::fs::write(archive.join("ok.json"), "{}").unwrap();
        let err = census(&seats, &archive, 7.0, NOW).unwrap_err();
        assert!(err.contains("bad.json"), "{err}");
        // A present-but-empty live dir is the same refusal the recheck's abort was for.
        std::fs::remove_file(seats.join("bad.json")).unwrap();
        let err = census(&seats, &archive, 7.0, NOW).unwrap_err();
        assert!(err.contains("no .json"), "{err}");
        // A corrupt store file fails the count by name.
        write(&seats.join("owner.json"), &json!({
            "seat": "owner", "cli": "devin", "harness": "vendor-cli",
            "config_home": home.join("devin-cli/config").to_string_lossy(),
        }));
        let store = store_at(&home);
        std::fs::create_dir_all(store.parent().unwrap()).unwrap();
        std::fs::write(&store, b"not a database").unwrap();
        let err = census(&seats, &archive, 7.0, NOW).unwrap_err();
        assert!(err.contains("did not open") || err.contains("did not read"), "{err}");
        let _ = std::fs::remove_dir_all(seats.parent().unwrap());
    }
}
