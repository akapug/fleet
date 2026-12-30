
use super::*;

/// The questions the daemon before this one left, under `.state/`.
const OWED_QUESTIONS: &str = "editcheck-owed.json";
/// The most questions one stop hands on, the newest.
const OWED_MAX: usize = 200;

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(super) struct Owed {
    session: String,
    path: String,
    /// The text asked about, where a run or a wait had read it: another text there now starts anew.
    sha256: Option<String>,
    known: f64,
    swept: bool,
    attempts: Attempts,
    told: Vec<Finding>,
}

impl Owed {
    fn new(key: Key, attempts: Attempts, snap: Snap) -> Self {
        Self { session: key.session, path: key.path, sha256: snap.content_sha256, known: snap.known, swept: snap.swept, attempts, told: snap.told.to_vec() }
    }
}

/// Read, and not asked yet: per state dir, those of sessions that made no call since.
static LEFT: Mutex<BTreeMap<PathBuf, Vec<Owed>>> = Mutex::new(BTreeMap::new());

/// Those left in `global_dir`, with the file of the daemon before this one when it has come: that one drains for some
/// seconds beside this one and writes last of all.
fn left<'a>(all: &'a mut BTreeMap<PathBuf, Vec<Owed>>, global_dir: &Path) -> &'a mut Vec<Owed> {
    let rows = all.entry(global_dir.to_path_buf()).or_default();
    let file = global_dir.join(".state").join(OWED_QUESTIONS);
    // fail-open-allow: no file is nothing owed, and what an unread one names is left to the next sweep
    if let Ok(bytes) = fleetd_infra::fs::read_regular(&file) {
        if std::fs::remove_file(&file).is_ok() {
            rows.extend(serde_json::from_slice::<Vec<Owed>>(&bytes).unwrap_or_default());
        }
    }
    rows
}

/// Every question of `global_dir` that waits or runs, taken out of the worker: it asks none of them from here on.
pub(super) fn owing(state: &mut WorkerState, global_dir: &Path) -> Vec<Owed> {
    let mut owed: BTreeMap<Key, (Attempts, Snap)> = BTreeMap::new();
    state.in_flight.retain(|(_, path), flight| {
        if flight.leader.0 != global_dir {
            return true;
        }
        let key = Key { global_dir: global_dir.to_path_buf(), session: flight.leader.1.clone(), path: path.to_string_lossy().into_owned() };
        owed.insert(key, flight.asked.clone());
        owed.extend(std::mem::take(&mut flight.waiters).into_iter().map(|(key, snap)| (key, (Attempts::default(), snap))));
        false
    });
    // A newer text that waits for the run of an older one takes its place.
    state.pending.retain(|key, p| {
        if key.global_dir != global_dir {
            return true;
        }
        owed.insert(key.clone(), (p.attempts, p.snap.clone()));
        false
    });
    owed.into_iter().map(|(key, (attempts, snap))| Owed::new(key, attempts, snap)).collect()
}

/// The last act of a front that stops, once no call is under way: write down what it still owes. A front that is killed
/// writes nothing, and its questions come back by the next sweep.
pub fn hand_on(global_dir: &Path, within: Duration) {
    let mut owed = std::mem::take(left(&mut LEFT.lock().unwrap_or_else(|e| e.into_inner()), global_dir));
    if let Some(worker) = WORKER.get() {
        let (reply, answer) = channel();
        let _ = worker.tx.send(Msg::HandOn { global_dir: global_dir.to_path_buf(), reply });
        owed.extend(answer.recv_timeout(within).unwrap_or_default());
    }
    if owed.is_empty() {
        return;
    }
    owed.sort_by(|a, b| b.known.total_cmp(&a.known));
    owed.truncate(OWED_MAX);
    let written = serde_json::to_vec(&owed).map_err(std::io::Error::other).and_then(|doc| atomic_write_no_sync(&global_dir.join(".state").join(OWED_QUESTIONS), &doc, 0o600));
    if let Err(e) = written {
        eprintln!("editcheck: {} open questions are not handed on: {e}", owed.len());
    }
}

/// At a call of a session: ask what the daemon before this one still owed it.
pub(super) fn ask_owed(global_dir: &Path, front_root: &Path, settings: &BTreeMap<String, Value>, environ: &BTreeMap<String, String>, payload: &Map<String, Value>, knobs: &Knobs) {
    let Some(sd) = payload_sd(global_dir, payload) else { return };
    let mine: Vec<Owed> = {
        let mut all = LEFT.lock().unwrap_or_else(|e| e.into_inner());
        let rows = left(&mut all, global_dir);
        let (mine, others) = std::mem::take(rows).into_iter().partition(|o| session_dir(global_dir, &o.session) == sd);
        *rows = others;
        mine
    };
    if mine.is_empty() {
        return;
    }
    let Some((_, snap)) = session_snap(global_dir, front_root, settings, environ, payload, knobs) else { return };
    let oldest = now_epoch() - knobs.sweep_age_s;
    for owed in mine.into_iter().filter(|o| o.known >= oldest) {
        let _ = worker().tx.send(Msg::Owed(Box::new((owed, snap.clone()))));
    }
}

/// Queue one question handed on, past the quiet window it had: the same text goes on where it stood, another text is asked
/// as a new one, and a file that is gone, or that this daemon was already asked about, is not asked.
pub(super) fn requeue(state: &mut WorkerState, owed: Owed, mut snap: Snap) {
    let path = PathBuf::from(&owed.path);
    let Ok((mtime, len)) = std::fs::metadata(&path).and_then(|m| Ok((m.modified()?, m.len()))) else { return };
    let key = Key { global_dir: snap.global_dir.clone(), session: owed.session, path: owed.path };
    if state.pending.contains_key(&key) {
        return;
    }
    snap.swept = owed.swept;
    snap.known = owed.known;
    let mut attempts = Attempts::default();
    if owed.sha256.is_some() && file_sha256_for_meta(&path, mtime, len) == owed.sha256 {
        attempts = owed.attempts;
        snap.content_sha256 = owed.sha256;
        snap.told = Arc::new(owed.told);
    }
    state.pending.insert(key, Pending { mtime, len, not_before: Instant::now(), forced: false, attempts, queued: None, blocked_on: None, snap });
}
