//! What the landing system answered: its own log (`<global>/land/<project>.jsonl`), followed with
//! [fleetd_land::log::Tail], which reads only the lines written since the last look. The log is hundreds of MB, so the
//! first read of a big one runs on a thread of its own and a draw never waits for it: until it ends the answer is an
//! error, never a number. Rows of a kind this console does not know are passed over by the reader.

use fleetd_land::lands::{Back, Land, Lands};
use fleetd_land::log::{Event, Tail};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, TryLockError};

/// The most new bytes a draw reads itself; more is read behind it.
const INLINE_BYTES: u64 = 8 << 20;
/// The answer while the first read of a log runs: not yet, which is no fault and is never held (backing.rs found_nothing).
pub(crate) const STILL_READING: &str = "the landing log is still being read";
/// The newest landings kept of each log, and as many of what was sent back.
const KEEP: usize = 20_000;

/// What one log says, oldest first.
#[derive(Default)]
pub(crate) struct Said {
    pub landed: Vec<Land>,
    pub back: Vec<Back>,
}

#[derive(Clone, Default)]
struct Seen {
    said: Arc<Said>,
    /// Moves whenever `said` does.
    turn: u64,
    /// The file length it was read to; None before the first whole read.
    len: Option<u64>,
    why: Option<String>,
}

#[derive(Default)]
struct Followed {
    work: Mutex<(Tail, Lands)>,
    seen: Mutex<Seen>,
}

/// One project's answers and the number of the reading they are from.
pub(crate) struct Project {
    pub name: String,
    pub said: Arc<Said>,
    pub turn: u64,
}

fn followed() -> &'static Mutex<BTreeMap<PathBuf, Arc<Followed>>> {
    static LOGS: OnceLock<Mutex<BTreeMap<PathBuf, Arc<Followed>>>> = OnceLock::new();
    LOGS.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            use fleetd_infra::heap::Reading;
            let r = Reading::new("console.estate.engine_lands", "engine_lands.rs:LOGS", "KEEP").bound(KEEP);
            Some(vec![match LOGS.get() {
                None => r.entries(0).bytes(0),
                Some(logs) => r.read(logs, |r, logs| {
                    let n: usize = logs.values().map(|f| f.seen.lock().map_or(0, |s| s.said.landed.len() + s.said.back.len())).sum();
                    r.entries(n).bytes((n * 256) as u64)
                }),
            }])
        });
        Mutex::default()
    })
}

fn held<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Brings what is held of one log up to its file. Another draw already doing it: nothing to do.
fn follow(log: &Followed, path: &Path) {
    let mut work = match log.work.try_lock() {
        Ok(work) => work,
        Err(TryLockError::Poisoned(e)) => e.into_inner(),
        Err(TryLockError::WouldBlock) => return,
    };
    let len = std::fs::metadata(path).map(|m| m.len()).ok();
    let (tail, lands) = &mut *work;
    let mut delta = Vec::new();
    let read = tail.fold(path, |e| {
        if matches!(e.event, Event::Asked(_) | Event::Through { .. } | Event::Landed(_) | Event::Refused { .. } | Event::TakenOut { .. }) {
            delta.push(e);
        }
    });
    let anew = match read {
        Ok((anew, _)) => anew,
        Err(fault) => {
            held(&log.seen).why = Some(fault.0);
            return;
        }
    };
    if anew {
        *lands = Lands::default();
    }
    let changed = anew || !delta.is_empty();
    lands.add(delta);
    lands.landed.drain(..lands.landed.len().saturating_sub(KEEP));
    lands.back.drain(..lands.back.len().saturating_sub(KEEP));
    let mut seen = held(&log.seen);
    if changed {
        seen.said = Arc::new(Said { landed: lands.landed.clone(), back: lands.back.clone() });
        seen.turn += 1;
    }
    seen.len = len;
    seen.why = None;
}

/// What landed, as the seats ask it (a seat's value and its last land), by the landing's own reader of its logs
/// (fleetd_land::lands). Bound here so that fleetd-seats and what builds on it alone do not build against the engine.
pub fn seat_lands(global: &Path) -> fleetd_seats::bodies::Lands {
    let folder = global.join(fleetd_land::lands::FOLDER);
    let every = Mutex::new(fleetd_land::lands::Every::default());
    Arc::new(move || {
        let mut every = held(&every);
        let why = match every.read(&folder) {
            Err(fault) => Some(fault.0),
            Ok(_) => every.logs().next().is_none().then(|| format!("no log of a landing in {}", folder.display())),
        };
        let landed = every.landed().map(|(_, l)| fleetd_seats::bodies::Land {
            seat: l.author.clone(),
            tip: l.asked.as_ref().map_or(&l.commit, |(tip, _)| tip).to_string(),
            at_ms: l.at_ms,
        });
        (landed.collect(), why)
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
            let log = Arc::clone(held(followed()).entry(path.clone()).or_default());
            let len = std::fs::metadata(&path).map_err(|e| (path.clone(), e.to_string()))?.len();
            let read_to = held(&log.seen).len;
            if read_to != Some(len) {
                if len.saturating_sub(read_to.unwrap_or(0)) <= INLINE_BYTES {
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
            if let Some(why) = seen.why {
                return Err((path, why));
            }
            if seen.len.is_none() {
                return Err((path, STILL_READING.to_owned()));
            }
            Ok(Project { name, said: seen.said, turn: seen.turn })
        })
        .collect();
    asked.into_iter().collect()
}
