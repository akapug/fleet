//! What the landing system answered: its own log (`<global>/land/<project>.jsonl`), followed with
//! [fleetd_land::log::Tail], which reads only the lines written since the last look. The log is hundreds of MB, so the
//! first read of a big one runs on a thread of its own and a draw never waits for it: until it ends the answer is an
//! error, never a number. Rows of a kind this console does not know are passed over by the reader.

use fleetd_infra::filecache::FileStamp;
use fleetd_land::lands::{Back, Land, Lands};
use fleetd_land::log::{Event, Tail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, TryLockError};
use std::time::{Duration, Instant};

/// The most new bytes a draw reads itself; more is read behind it.
const INLINE_BYTES: u64 = 8 << 20;
/// The answer while the first read of a log runs: not yet, which is no fault and is never held (backing.rs found_nothing).
pub(crate) const STILL_READING: &str = "the landing log is still being read";
/// The newest landings kept of each log, and as many of what was sent back.
const KEEP: usize = 20_000;
const SNAPSHOT_EVERY: Duration = Duration::from_secs(600);

/// The landings of a log, shared with whoever follows it.
pub(crate) type Landed = Vec<Arc<Land>>;

/// What one log says, oldest first.
#[derive(Default)]
pub(crate) struct Said {
    pub landed: Landed,
    pub back: Vec<Back>,
    pub waits: Vec<(String, String, u64)>,
}

#[derive(Clone, Default)]
struct Seen {
    said: Arc<Said>,
    /// Moves whenever `said` does.
    turn: u64,
    /// A fold replaces the log. Equal lengths mean unchanged only on the same device and inode.
    file: Option<FileStamp>,
    why: Option<String>,
    /// When the reading was last the whole file; None until this process has read it.
    at: Option<Instant>,
}

thread_local! { static BESIDE: std::cell::Cell<Option<Duration>> = const { std::cell::Cell::new(None) }; }

/// Runs `draw`, which somebody waits for, without following a log that grew: a reading this process holds is given
/// and the log is followed beside it. -> `draw`'s answer, and the seconds since the oldest reading given was whole.
pub(crate) fn beside<T>(draw: impl FnOnce() -> T) -> (T, u64) {
    struct Over;
    impl Drop for Over { fn drop(&mut self) { BESIDE.set(None); } }
    let _over = Over;
    BESIDE.set(Some(Duration::ZERO));
    let out = draw();
    (out, BESIDE.get().unwrap_or_default().as_secs())
}

/// Whether somebody waits for this draw ([`beside`]).
pub(crate) fn waited() -> bool {
    BESIDE.get().is_some()
}

/// An answer given from a reading `age` old, to a draw somebody waits for: that draw is dated at least as old.
pub(crate) fn given_from(age: Duration) {
    if let Some(oldest) = BESIDE.get() {
        BESIDE.set(Some(oldest.max(age)));
    }
}

/// One followed log's resumable fold: the tail's cursor and the lands it folded, plus when the pair
/// was last written to [`follow_snapshot`].
#[derive(Default)]
struct Work {
    tail: Tail,
    lands: Lands,
    saved: Option<Instant>,
}

#[derive(Default)]
struct Followed {
    work: Mutex<Work>,
    seen: Mutex<Seen>,
}

/// Snapshot schema version: bumped whenever `Lands` gains fields or folds new event kinds
/// (v3: `words::No` inside `Event::Beat`; v4: `Land::danger_where` from `Touched::danger_where`; v5: `Land::out_at_ms`; v6: `Land::cured`; v7: `Land::cured_by_author`; v8: `Land::retracted` from `words::Retract`)
/// that old snapshots would have skipped, so the next start reads the log cold once and backfills them.
const SNAP_VERSION: u8 = 8;

impl Followed {
    /// The state a snapshot left for this log, or a cold one: a missing, torn, older-version or foreign snapshot is no state and the next look reads the log whole, as before.
    fn load(path: &Path) -> Followed {
        let snap = follow_snapshot(path).and_then(|at| {
            // fail-open-allow: a snapshot is a cache; none or a torn one reads the log cold, as before.
            let text = std::fs::read_to_string(&at).ok()?; // fail-open-allow: no snapshot is no state
            serde_json::from_str::<Snap>(&text).ok().filter(|s| s.v == SNAP_VERSION) // fail-open-allow: a torn or older snapshot is no state
        });
        let (work, said) = match snap {
            Some(s) => {
                let said = Said { landed: s.lands.landed.clone(), back: s.lands.back.clone(), waits: waits_of(&s.lands) };
                (Work { tail: s.tail, lands: s.lands, saved: None }, said)
            }
            None => (Work::default(), Said::default()),
        };
        Followed { work: Mutex::new(work), seen: Mutex::new(Seen { said: Arc::new(said), ..Seen::default() }) }
    }
}

/// What [`follow_snapshot`] writes: the tail's cursor and the lands it folded, as one document.
#[derive(serde::Serialize, serde::Deserialize)]
struct Snap {
    v: u8,
    tail: Tail,
    lands: Lands,
}

fn follow_snapshot(log: &Path) -> Option<PathBuf> {
    let folder = log.parent()?;
    let folder_name = folder.file_name()?.to_str()?;
    let stem = log.file_stem()?.to_str()?;
    Some(folder.with_file_name(format!("{folder_name}.{stem}.follow-state")))
}

/// Writes the followed state whole by one atomic replace: a reader that finds it resumes where this
/// one stopped; one that finds none, or one that does not read, starts cold as before.
fn save_snapshot(path: &Path, tail: &Tail, lands: &Lands) -> Result<(), String> {
    #[derive(serde::Serialize)]
    struct Ref<'a> {
        v: u8,
        tail: &'a Tail,
        lands: &'a Lands,
    }
    let text = serde_json::to_string(&Ref { v: SNAP_VERSION, tail, lands }).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 })
        .map_err(|e| e.to_string())
}

/// One project's answers and the number of the reading they are from.
pub(crate) struct Project {
    pub name: String,
    pub said: Arc<Said>,
    pub turn: u64,
}

/// The branches the log says were handed in and have no answer, oldest first.
fn waits_of(lands: &Lands) -> Vec<(String, String, u64)> {
    lands.waits().map(|(branch, tip, at)| (branch.to_owned(), tip.to_string(), at)).collect()
}

fn followed() -> &'static Mutex<BTreeMap<PathBuf, Arc<Followed>>> {
    static LOGS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Followed>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        Mutex::default()
    })
}

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

fn file_stamp(path: &Path) -> std::io::Result<FileStamp> {
    Ok(FileStamp::from_meta(&std::fs::metadata(path)?))
}

/// Brings what is held of one log up to its file. Another draw already doing it: nothing to do.
fn follow(log: &Followed, path: &Path) {
    let mut work = match log.work.try_lock() {
        Ok(work) => work,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    let file = file_stamp(path).ok();
    let w = &mut *work;
    let mut delta = Vec::new();
    let read = w.tail.fold(path, |e| {
        let keep = match &e.event {
            Event::Asked(_)
            | Event::Through { .. }
            | Event::Landed(_)
            | Event::Refused { .. }
            | Event::TakenOut { .. }
            | Event::Read { .. }
            | Event::ReadAfter { .. } => true,
            Event::Beat { did, .. } => fleetd_land::words::no(did).is_some() || fleetd_land::words::retract(did).is_some(),
            _ => false,
        };
        if keep {
            delta.push(e);
        }
    });
    let (anew, read_bytes) = match read {
        Ok(got) => got,
        Err(fault) => {
            held(&log.seen).why = Some(fault.0);
            return;
        }
    };
    if anew {
        w.lands = Lands::default();
    }
    let changed = anew || !delta.is_empty();
    w.lands.add(delta);
    w.lands.landed.drain(..w.lands.landed.len().saturating_sub(KEEP));
    w.lands.back.drain(..w.lands.back.len().saturating_sub(KEEP));
    let mut seen = held(&log.seen);
    if changed {
        seen.said = Arc::new(Said { landed: w.lands.landed.clone(), back: w.lands.back.clone(), waits: waits_of(&w.lands) });
        seen.turn += 1;
    }
    (seen.file, seen.at) = (file, Some(Instant::now()));
    seen.why = None;
    drop(seen);
    // The cursor moved: snapshot the fold so the next start resumes at it instead of reading the
    // whole log again. A failed write only means the next start reads cold, as before, and the mark
    // still moves so a failing disk is not written at every look.
    if read_bytes > 0 && w.saved.is_none_or(|at| at.elapsed() >= SNAPSHOT_EVERY) {
        if let Some(at) = follow_snapshot(path) {
            let _ = save_snapshot(&at, &w.tail, &w.lands);
        }
        w.saved = Some(Instant::now());
    }
}

pub fn seat_lands(global: &Path, shared: Arc<fleetd_land::lands::SharedEvery>) -> fleetd_seats::bodies::Lands {
    let folder = global.join(fleetd_land::lands::FOLDER);
    Arc::new(move || {
        shared.read_with_fault(&folder, |every, _, fault| {
            let why = match fault {
                Some(fault) => Some(fault.0),
                None => every
                    .logs()
                    .next()
                    .is_none()
                    .then(|| format!("no log of a landing in {}", folder.display())),
            };
            let landed = every.landed().map(|(_, l)| fleetd_seats::bodies::Land {
                seat: l.author.clone(),
                tip: l.asked.as_ref().map_or(&l.commit, |(tip, _)| tip).to_string(),
                at_ms: l.at_ms,
            });
            (landed.collect(), why)
        })
    })
}

/// Every project that has a log under `global`, with what it landed. Err: one of them is not read, so no count of
/// landings would be whole.
pub(crate) fn read(global: &Path) -> Result<Vec<Project>, (PathBuf, String)> {
    let dir = global.join("land");
    let files = match std::fs::read_dir(&dir) {
        Ok(files) => files,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err((dir, e.to_string())),
    };
    let mut logs = Vec::new();
    for file in files {
        let path = file.map_err(|e| (dir.clone(), e.to_string()))?.path();
        let name = path.file_name().and_then(|n| n.to_str()).and_then(|n| n.strip_suffix(".jsonl"));
        // <project>.jsonl is a log; <project>.unread.jsonl and the like are not.
        if let Some(name) = name.filter(|n| !n.contains('.')).map(str::to_owned) {
            logs.push((name, path));
        }
    }
    logs.sort();
    // Every log is asked before the first one not read yet answers for all of them, so their first reads run together.
    let asked: Vec<_> = logs.into_iter()
        .map(|(name, path)| {
            let log = Arc::clone(held(followed()).entry(path.clone()).or_insert_with(|| Arc::new(Followed::load(&path))));
            let file = file_stamp(&path).map_err(|e| (path.clone(), e.to_string()))?;
            let (prior, at) = { let seen = held(&log.seen); (seen.file, seen.at) };
            if prior == Some(file) {
                held(&log.seen).at = at.map(|_| Instant::now());
            } else {
                let waits = BESIDE.get().is_none() || at.is_none();
                let read_to = prior.filter(|p| p.dev == file.dev && p.ino == file.ino && p.len <= file.len).map_or(0, |p| p.len);
                if waits && file.len - read_to <= INLINE_BYTES {
                    follow(&log, &path);
                } else {
                    let (log, path) = (Arc::clone(&log), path.clone());
                    std::thread::Builder::new()
                        .name("engine-lands".into())
                        .spawn(move || fleetd_infra::dutyio::fold("engine-lands", || follow(&log, &path)))
                        .map_err(|e| (dir.clone(), e.to_string()))?;
                }
            }
            let seen = held(&log.seen).clone();
            if let (Some(at), true) = (seen.at, seen.file != Some(file)) {
                given_from(at.elapsed());
            }
            if let Some(why) = seen.why {
                return Err((path, why));
            }
            if seen.file.is_none() {
                return Err((path, STILL_READING.to_owned()));
            }
            Ok(Project { name, said: seen.said, turn: seen.turn })
        })
        .collect();
    asked.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;

    /// One asked+landed pair as the land door writes it.
    fn pair(seq: u64, at: u64, id: &str, tip: &str, merge: &str) -> String {
        let asked = json!({"id": id, "project": "toy", "author": "s", "author_family": "x",
            "tip": tip, "base": "c".repeat(40), "asked_at_ms": at});
        let landed = json!({"change": id, "author": "s",
            "place": {"commit": merge, "tree": "d".repeat(40), "parent": "c".repeat(40)},
            "touched": {"paths": [], "parts": [], "dangers": []}, "chosen": [], "asked_at_ms": at, "waited": []});
        format!("{}\n{}\n",
            json!({"seq": seq, "at_ms": at, "event": {"asked": asked}}),
            json!({"seq": seq + 1, "at_ms": at, "event": {"landed": landed}}))
    }

    /// A temp land folder holding `toy.jsonl` with `rows`, and the log's path.
    fn folder(tag: &str, rows: &str) -> (PathBuf, PathBuf) {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("engine-lands-{tag}-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = dir.join("toy.jsonl");
        fs::write(&log, rows).unwrap();
        (dir, log)
    }

    fn landed_of(f: &Followed) -> Vec<String> {
        held(&f.seen).said.landed.iter().map(|l| l.branch.clone()).collect()
    }

    /// danger: lost-data: a restarted reader that re-reads the whole log, or one whose snapshot resume drops or doubles a landing, answers the console's lands wrong; without this a cold re-read per start ships green.
    #[test]
    fn a_restarted_follow_resumes_at_its_snapshot_and_a_bad_one_reads_cold() {
        let first_rows = pair(1, 1, "lane/a", &"a".repeat(40), &"e".repeat(40));
        let (dir, log) = folder("resume", &first_rows);
        let snap = follow_snapshot(&log).expect("a snapshot path");

        // The first process follows the log whole and leaves its state snapshotted.
        let first = Followed::load(&log);
        follow(&first, &log);
        assert_eq!(landed_of(&first), ["lane/a"], "{:?}", held(&first.seen).why);
        assert!(snap.exists(), "the followed state snapshots for the next start");
        let saved = serde_json::from_str::<Snap>(&fs::read_to_string(&snap).unwrap()).expect("the snapshot reads");
        assert_eq!(saved.lands.landed.len(), 1, "the snapshot holds what the log said");
        let covered = first_rows.len();

        // What the log gains while the reader is down: one more landing. Then everything the
        // cursor already covered is corrupted in place — same inode, longer file, so no `anew`:
        // a reader that re-reads the prefix faults on it, one that resumes never meets it.
        let second_rows = pair(3, 2, "lane/b", &"b".repeat(40), &"f".repeat(40));
        let mut text = fs::read_to_string(&log).unwrap();
        text.push_str(&second_rows);
        fs::write(&log, &text).unwrap();
        let whole = fs::read(&log).unwrap();
        let mut corrupt = vec![b'!'; covered];
        corrupt.extend_from_slice(&whole[covered..]);
        fs::write(&log, &corrupt).unwrap();

        // The restarted reader resumes at the cursor: its seen already names the first landing
        // before it folds, and the fold adds only the appended rows.
        let second = Followed::load(&log);
        assert_eq!(landed_of(&second), ["lane/a"], "the snapshot's lands answer before the first fold");
        follow(&second, &log);
        assert_eq!(landed_of(&second), ["lane/a", "lane/b"], "the resumed fold took only the appended bytes: {:?}", held(&second.seen).why);

        // A torn or unversioned (v1) snapshot is no state: the next look reads the log whole and
        // faults on the corrupt prefix, as a cold read must.
        fs::write(&snap, "{not json").unwrap();
        let cold = Followed::load(&log);
        follow(&cold, &log);
        assert!(held(&cold.seen).why.is_some(), "a cold read of the corrupt log faults");

        let mut v1: serde_json::Value = serde_json::to_value(&saved).unwrap();
        v1.as_object_mut().unwrap().remove("v");
        fs::write(&snap, v1.to_string()).unwrap();
        let cold_v1 = Followed::load(&log);
        assert!(landed_of(&cold_v1).is_empty(), "an unversioned v1 snapshot must be ignored so new fields backfill on cold read");

        let mut v3: serde_json::Value = serde_json::to_value(&saved).unwrap();
        v3["v"] = json!(3);
        fs::write(&snap, v3.to_string()).unwrap();
        let cold_v3 = Followed::load(&log);
        assert!(landed_of(&cold_v3).is_empty(), "a v3 snapshot must be ignored so danger_where backfills on cold read");

        let _ = fs::remove_file(&snap);
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: lost-data: a log replaced under the snapshot (a compaction's rename) that resumes anyway answers landings the new log never wrote and drops the ones it did; without this a stale cursor ships green.
    #[test]
    fn a_replaced_log_reads_cold_once() {
        let rows = pair(1, 1, "lane/a", &"a".repeat(40), &"e".repeat(40));
        let (dir, log) = folder("inode", &rows);
        let first = Followed::load(&log);
        follow(&first, &log);
        let snap = follow_snapshot(&log).unwrap();
        assert!(snap.exists());

        let newer = dir.join("toy.jsonl.new");
        fs::write(&newer, format!("{}{}", rows, pair(3, 2, "lane/b", &"b".repeat(40), &"f".repeat(40)))).unwrap();
        fs::rename(&newer, &log).unwrap();

        let second = Followed::load(&log);
        follow(&second, &log);
        assert_eq!(landed_of(&second), ["lane/a", "lane/b"], "{:?}", held(&second.seen).why);

        // A resident console can miss the shorter file and next see it at exactly the old length.
        let land = dir.join("land");
        fs::create_dir(&land).unwrap();
        let live = land.join("toy.jsonl");
        fs::write(&live, &rows).unwrap();
        let branch = || read(&dir).unwrap()[0].said.landed[0].branch.clone();
        assert_eq!(branch(), "lane/a");
        fs::write(&newer, pair(1, 2, "lane/b", &"b".repeat(40), &"f".repeat(40))).unwrap();
        assert_eq!(fs::metadata(&newer).unwrap().len(), rows.len() as u64);
        fs::rename(&newer, &live).unwrap();
        assert_eq!(branch(), "lane/b");

        let _ = fs::remove_file(&snap);
        let _ = fs::remove_dir_all(&dir);
    }
}
