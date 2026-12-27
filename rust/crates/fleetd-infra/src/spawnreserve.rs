//! THE RECORD. One file, `{"version": 1, "takes": {<id>: {"at": <epoch>, "session": ..., "seat": ..., "root": ...}}}`,
//! kept beside its lock `<path>.lock`. Every read and write is one read-modify-write under that lock
//! ([`under_lock`]), so two hook processes never both read the same count. A take is pruned once it is past
//! `subagent_cap.reservation_ttl_s` (its launch never produced a record) or once its subagent's own harness record
//! appeared in the tree it named (the census counts it from then on, so counting it twice would refuse a lane the
//! census already sees).
//!
//! The hooks crate owns the taking and the release (`fleetd_hooks::spawnreserve`); the planner's census reads the
//! takes to count them (`census::Knobs::reserving`). Both read this one format, never a copy of it.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::fs::{create_private_dirs, read_no_follow, replace_atomic, LockGuard, ReplaceOptions};

/// The record's file name under `<state root>/.state/rulehost/`.
pub const FILE: &str = "spawn-reservations.json";
/// The record format this module reads and writes.
pub const VERSION: i64 = 1;
/// The record's whole-file bound: past it nothing is read, so a corrupted or hostile file can never cost a hook more.
pub const MAX_BYTES: u64 = 64 << 10;
/// The setting bounding a take's life: the TTL a launch's reservation is pruned at.
pub const TTL_KEY: &str = "subagent_cap.reservation_ttl_s";
/// The setting that turns the reservation off (no take is made; the census alone decides, the old way).
pub const ON_KEY: &str = "subagent_cap.reserve_lanes";
/// The lock wait, the effects journal's own default.
pub const LOCK_WAIT: Duration = Duration::from_millis(5_000);
const LOCK_POLL: Duration = Duration::from_millis(5);

/// Where the record lives: the hooks state root's rulehost folder, beside the effects journal and the cap snapshot.
pub fn path(state_root: &Path) -> PathBuf {
    state_root.join(".state").join("rulehost").join(FILE)
}

fn lock_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

/// One take, as the guard, the release and the census read it back.
#[derive(Clone, Debug, PartialEq)]
pub struct Take {
    pub id: String,
    pub at: f64,
    pub session: Option<String>,
    pub seat: Option<String>,
    /// The session transcript folder the subagent's record will appear under, when the payload named it.
    pub root: Option<String>,
    pub rows: Vec<String>,
    /// Who started this take (`"in-agent"` or `"lane-fill"`), for refusal lines that name the holder.
    pub kind: Option<String>,
}

impl Take {
    fn json(&self) -> serde_json::Value {
        let mut obj = serde_json::Map::from_iter([
            ("at".into(), serde_json::json!(self.at)),
            ("session".into(), serde_json::json!(self.session)),
            ("seat".into(), serde_json::json!(self.seat)),
            ("root".into(), serde_json::json!(self.root)),
        ]);
        if !self.rows.is_empty() {
            obj.insert("rows".into(), serde_json::json!(self.rows));
        }
        if let Some(kind) = &self.kind {
            obj.insert("kind".into(), serde_json::json!(kind));
        }
        serde_json::Value::Object(obj)
    }

    fn from_json(id: &str, v: &serde_json::Value) -> Option<Take> {
        let text = |k: &str| match v.get(k) {
            None | Some(serde_json::Value::Null) => Some(None),
            Some(value) => value.as_str().map(|s| Some(s.to_owned())),
        };
        let rows = match v.get("rows") {
            None | Some(serde_json::Value::Null) => Vec::new(),
            Some(serde_json::Value::Array(a)) => a.iter().filter_map(serde_json::Value::as_str).map(str::to_owned).collect(),
            Some(_) => return None,
        };
        Some(Take {
            id: id.to_owned(),
            at: v.get("at")?.as_f64().filter(|a| a.is_finite())?,
            session: text("session")?,
            seat: text("seat")?,
            root: text("root")?,
            rows,
            kind: text("kind")?,
        })
    }

    pub fn conflicting_row<'a>(&'a self, row: &str) -> Option<&'a str> {
        self.rows
            .iter()
            .find(|r| crate::helperplaces::row_keys_conflict(r, row))
            .map(String::as_str)
    }

    /// Whether this in-flight take conflicts with `row` (`task/N` or `task/N#part`).
    pub fn holds_row(&self, row: &str) -> bool {
        self.conflicting_row(row).is_some()
    }

    /// Plain description of who holds this take, for refusal lines naming who has a row.
    pub fn owner_words(&self) -> String {
        let kind = self.kind.as_deref().unwrap_or("in-flight");
        match self.seat.as_deref().filter(|s| !s.is_empty()) {
            Some(seat) => format!("{kind} helper {} of {seat}", self.id),
            None => format!("{kind} helper {}", self.id),
        }
    }
}

impl Take {
    /// Whether this take belongs to `(session, seat)`: matching sessions isolate distinct sessions;
    /// otherwise matching seats isolate distinct seats; an unnamed take (`session: None, seat: None`)
    /// matches any caller. Another seat's or session's in-flight take never consumes this seat's cap.
    pub fn belongs_to(&self, session: Option<&str>, seat: Option<&str>) -> bool {
        let own_sess = self.session.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let ask_sess = session.map(str::trim).filter(|s| !s.is_empty());
        if let (Some(a), Some(b)) = (own_sess, ask_sess) {
            return a == b;
        }
        let own_seat = self.seat.as_deref().map(str::trim).filter(|s| !s.is_empty());
        let ask_seat = seat.map(str::trim).filter(|s| !s.is_empty());
        if let (Some(a), Some(b)) = (own_seat, ask_seat) {
            return a == b;
        }
        own_sess.is_none() && own_seat.is_none()
    }

    /// A lane holds until expiry or until the matching metadata and its regular transcript both exist.
    /// Tolerate clock rollback of up to 5 s, as the rest of the fleet's stamps do.
    pub fn holds(&self, now: f64, ttl: f64) -> bool {
        now - self.at < ttl && self.at <= now + 5.0 && !self.appeared()
    }

    /// Whether the subagent this take was made for is now in the census's tree: some `agent-*.meta.json` under
    /// `root` carries this take's `toolUseId` (the harness writes the launching tool call's id into the record).
    /// Correlating by that id, never by "a record appeared", keeps a take held while ANOTHER launch's record lands,
    /// and a record with no id (or another id) never settles this one.
    fn appeared(&self) -> bool {
        let Some(root) = self.root.as_deref() else { return false };
        let Ok(dir) = std::fs::read_dir(root) else { return false };
        dir.filter_map(Result::ok).map(|e| e.path()).any(|p| {
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            let Some(stem) = name.strip_suffix(".meta.json").filter(|s| s.starts_with("agent-")) else {
                return false;
            };
            let matches = crate::fs::read_regular(&p)
                .ok()
                .and_then(|b| serde_json::from_slice::<serde_json::Value>(&b).ok())
                .is_some_and(|doc| doc.get("toolUseId").and_then(serde_json::Value::as_str) == Some(self.id.as_str()));
            // The planner walks regular agent-*.jsonl files, not the metadata written first.
            matches && std::fs::symlink_metadata(p.with_file_name(format!("{stem}.jsonl"))).is_ok_and(|st| st.is_file())
        })
    }
}

/// Read the record's take map under `path`. An absent file is an empty map; an unreadable, over-bound or wrong-shaped
/// one is `Err`, never an empty guess.
fn read(path: &Path) -> Result<serde_json::Map<String, serde_json::Value>, String> {
    let bytes = match read_no_follow(path, MAX_BYTES, false) {
        Ok((bytes, _)) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(serde_json::Map::new()),
        Err(e) => return Err(format!("{} unreadable ({e})", path.display())),
    };
    let doc: serde_json::Value = crate::json::decode(&bytes).map_err(|e| format!("{} does not decode ({e})", path.display()))?;
    if doc.get("version").and_then(serde_json::Value::as_i64) != Some(VERSION) {
        return Err(format!("{} is not a version {VERSION} record", path.display()));
    }
    match doc.get("takes") {
        Some(serde_json::Value::Object(takes)) => Ok(takes.clone()),
        _ => Err(format!("{} holds no takes object", path.display())),
    }
}

/// Publish the take map whole, under the caller's held lock.
fn write_locked(path: &Path, takes: &BTreeMap<String, Take>) -> Result<(), String> {
    let out: serde_json::Map<String, serde_json::Value> = takes.iter().map(|(id, t)| (id.clone(), t.json())).collect();
    let doc = serde_json::json!({"version": VERSION, "takes": serde_json::Value::Object(out)});
    let text = crate::pyjson::dumps(&crate::pyjson::PyJson::from(&doc)) + "\n";
    // Never publish a record that even expiry and release cannot read back.
    if text.len() as u64 > MAX_BYTES {
        return Err(format!("{} would exceed {MAX_BYTES} bytes", path.display()));
    }
    replace_atomic(path, text.as_bytes(), ReplaceOptions { mode: 0o600 }).map_err(|e| format!("{}: {e}", path.display()))
}

// Whether this thread already holds the record's lock: a reader the lock holder calls back (the census a take
// samples under it) must read the record in place, since flock is taken per open file and a second open would wait
// on itself until the deadline. (A plain comment: a macro invocation takes no doc comment.)
thread_local! { static HELD: std::cell::RefCell<Vec<PathBuf>> = const { std::cell::RefCell::new(Vec::new()) }; }

struct HeldGuard;

impl Drop for HeldGuard {
    fn drop(&mut self) {
        HELD.with(|h| {
            h.borrow_mut().pop();
        });
    }
}

/// Read-modify-write the record under its one lock: `f` sees every take still in the file (no TTL filter) and what it
/// leaves is written back. An absent record is created by the first write; a read or lock fault is `Err`.
pub fn under_lock<R>(path: &Path, f: impl FnOnce(&mut BTreeMap<String, Take>) -> R) -> Result<R, String> {
    locked(path, true, f)
}

fn locked<R>(path: &Path, wait: bool, f: impl FnOnce(&mut BTreeMap<String, Take>) -> R) -> Result<R, String> {
    if HELD.with(|h| h.borrow().iter().any(|p| p == path)) {
        return update(path, f);
    }
    if let Some(parent) = path.parent() {
        create_private_dirs(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let _held = if wait {
        LockGuard::exclusive_until(&lock_path(path), Instant::now() + LOCK_WAIT, LOCK_POLL)
            .map_err(|e| format!("the spawn reservation lock did not answer ({e})"))?
    } else {
        LockGuard::try_exclusive(&lock_path(path)).map_err(|e| match e.kind() {
            std::io::ErrorKind::WouldBlock => "the spawn reservation lock is busy".to_owned(),
            _ => format!("the spawn reservation lock did not answer ({e})"),
        })?
    };
    HELD.with(|h| h.borrow_mut().push(path.to_path_buf()));
    let _reentrant = HeldGuard;
    update(path, f)
}

fn update<R>(path: &Path, f: impl FnOnce(&mut BTreeMap<String, Take>) -> R) -> Result<R, String> {
    let mut takes = BTreeMap::new();
    for (id, v) in read(path)? {
        let take = Take::from_json(&id, &v).ok_or_else(|| format!("{} holds an invalid take", path.display()))?;
        takes.insert(id, take);
    }
    let before = takes.clone();
    let out = f(&mut takes);
    if takes != before {
        write_locked(path, &takes)?;
    }
    Ok(out)
}

/// The takes holding a lane at `now`, pruned of the ones that do not: read under the lock (never half a launch's
/// write) and written back only when something was pruned. An absent record is no takes; a record that does not
/// read is `Err`, which a caller reports as an unread part, never as zero.
pub fn takes(state_root: &Path, ttl: f64, now: f64) -> Result<Vec<Take>, String> {
    let path = path(state_root);
    if !path.try_exists().map_err(|e| format!("{}: {e}", path.display()))? {
        return Ok(Vec::new());
    }
    // Resident::live_split holds the census mutex here. A launch holds the file lock and then
    // samples that same census. Report UNKNOWN on contention rather than waiting in reverse order.
    locked(&path, false, |takes| {
        takes.retain(|_, t| t.holds(now, ttl));
        takes.values().cloned().collect()
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Barrier};

    static SEQ: AtomicU64 = AtomicU64::new(1);

    fn scratch(tag: &str) -> PathBuf {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("fleetd-infra-spawnreserve-{tag}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn now() -> f64 {
        crate::time::UtcTimestamp::now().map(crate::time::UtcTimestamp::as_unix_f64).unwrap_or(0.0)
    }

    fn take(id: &str, root: Option<&Path>, at: f64) -> Take {
        Take { id: id.into(), at, session: None, seat: Some("seat-a".into()), root: root.map(|r| r.to_string_lossy().into_owned()), rows: Vec::new(), kind: None }
    }

    /// N writers at once: each takes one lane only while fewer than `cap` are held, all in one read-modify-write
    /// under the one lock. Exactly `cap` win. RED ON OLD SOURCE (a read then a write with no lock): every writer
    /// reads the same empty record and all N are admitted.
    #[test]
    fn concurrent_writers_never_hold_more_than_the_cap() {
        let root = scratch("race");
        let path = path(&root);
        let barrier = Arc::new(Barrier::new(8));
        let won = Arc::new(AtomicU64::new(0));
        let threads: Vec<_> = (0..8u64)
            .map(|n| {
                let (path, barrier, won) = (path.clone(), Arc::clone(&barrier), Arc::clone(&won));
                std::thread::spawn(move || {
                    barrier.wait();
                    // The one lock is held while `write_locked` fsyncs the record (`replace_atomic`), and its wait is LOCK_WAIT (5 s),
                    // so a slowed drive can make a racing writer time out on the lock. A timeout wrote nothing and judged nothing:
                    // retry it.
                    for attempt in 0..8u32 {
                        let got = match under_lock(&path, |takes| {
                            if takes.len() >= 3 {
                                return false;
                            }
                            takes.insert(format!("t{n}"), take(&format!("t{n}"), None, now()));
                            true
                        }) {
                            Ok(got) => got,
                            Err(why) if why.contains("lock did not answer") && attempt < 7 => {
                                std::thread::park_timeout(std::time::Duration::from_millis(25));
                                continue;
                            }
                            Err(why) => panic!("under_lock attempt {attempt}: {why}"),
                        };
                        if got {
                            won.fetch_add(1, Ordering::SeqCst);
                        }
                        break;
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }
        assert_eq!(won.load(Ordering::SeqCst), 3, "exactly the cap's width is admitted of 8 racing writers");
        assert_eq!(takes(&root, 120.0, now()).unwrap().len(), 3);
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A take is settled only by a record correlating with it: another launch's record (no id, another id) never
    /// settles it, and the one carrying its id does.
    #[test]
    fn a_take_is_settled_only_by_a_correlated_record() {
        let root = scratch("correlate");
        let tree = root.join("projects/p/sess/subagents");
        std::fs::create_dir_all(&tree).unwrap();
        let path = path(&root);
        under_lock(&path, |takes| takes.insert("toolu_A".into(), take("toolu_A", Some(&tree), now()))).unwrap();
        std::fs::write(tree.join("agent-x.meta.json"), "{}").unwrap();
        std::fs::write(tree.join("agent-y.meta.json"), r#"{"toolUseId":"toolu_other"}"#).unwrap();
        assert_eq!(takes(&root, 120.0, now()).unwrap().len(), 1, "another launch's record is not this take's");
        std::fs::write(tree.join("agent-z.meta.json"), r#"{"toolUseId":"toolu_A"}"#).unwrap();
        let transcript = tree.join("agent-z.jsonl");
        std::fs::create_dir(&transcript).unwrap();
        assert_eq!(takes(&root, 120.0, now()).unwrap().len(), 1, "a directory is not a transcript");
        std::fs::remove_dir(&transcript).unwrap();
        std::fs::write(transcript, "{}\n").unwrap();
        assert_eq!(takes(&root, 120.0, now()).unwrap().len(), 0, "the correlated record settles the take");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Past the TTL a take holds no lane (its launch never recorded), and a future stamp holds no longer than 5 s.
    #[test]
    fn a_take_past_its_ttl_holds_nothing() {
        let root = scratch("ttl");
        let at = now();
        let path = path(&root);
        under_lock(&path, |takes| {
            takes.insert("old".into(), take("old", None, at - 200.0));
            takes.insert("ahead".into(), take("ahead", None, at + 60.0));
        })
        .unwrap();
        assert_eq!(takes(&root, 120.0, at).unwrap().len(), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn census_does_not_wait_for_a_launch_that_needs_the_census() {
        let root = scratch("busy");
        let path = path(&root);
        under_lock(&path, |takes| takes.insert("a".into(), take("a", None, now()))).unwrap();
        let held = LockGuard::try_exclusive(&lock_path(&path)).unwrap();
        assert_eq!(takes(&root, 120.0, now()).unwrap_err(), "the spawn reservation lock is busy");
        drop(held);
        assert_eq!(takes(&root, 120.0, now()).unwrap().len(), 1);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn a_bad_row_is_unknown_and_never_rewritten_as_an_empty_or_unscoped_take() {
        let root = scratch("bad-row");
        let path = path(&root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        for row in [r#"{"at":"bad"}"#, r#"{"at":1,"session":42}"#] {
            let record = format!(r#"{{"version":1,"takes":{{"a":{row}}}}}"#);
            std::fs::write(&path, &record).unwrap();
            assert!(takes(&root, 120.0, 1.0).is_err());
            assert_eq!(std::fs::read_to_string(&path).unwrap(), record);
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn oversized_append_preserves_readable_reservations() {
        let root = scratch("full");
        let path = path(&root);
        under_lock(&path, |takes| takes.insert("a".into(), take("a", None, now()))).unwrap();
        let mut extra = take("b", None, now());
        extra.root = Some("x".repeat(MAX_BYTES as usize));
        assert!(under_lock(&path, |takes| takes.insert("b".into(), extra)).is_err());
        let left = takes(&root, 120.0, now()).unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id, "a");
        std::fs::remove_dir_all(root).unwrap();
    }

    /// An unreadable or corrupt record is an error, never "no takes", and MUST pop the reentrant lock guard so
    /// subsequent calls on the same thread do not bypass the file lock forever.
    #[test]
    fn a_corrupt_record_is_unread_not_empty() {
        let root = scratch("corrupt");
        let path = path(&root);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        assert!(takes(&root, 120.0, now()).is_err());
        assert!(HELD.with(|h| h.borrow().is_empty()), "reentrant lock guard leaked after read error");
        assert!(under_lock(&path, |takes| takes.len()).is_err());
        assert!(HELD.with(|h| h.borrow().is_empty()), "reentrant lock guard leaked after under_lock error");
        let _ = std::fs::remove_dir_all(&root);
    }
}
