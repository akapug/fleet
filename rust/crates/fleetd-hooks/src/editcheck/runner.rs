use super::*;

pub(super) fn run(rx: Receiver<Msg>, tx: Sender<Msg>) {
    let mut state = WorkerState {
        pending: BTreeMap::new(),
        in_flight: HashMap::new(),
        gates: HashMap::new(),
        checked: HashMap::new(),
        resting: HashMap::new(),
        stopped: HashMap::new(),
        lost: HashMap::new(),
        content_checked: ContentCache::new(CHECKED_CACHE_CAP, CONTENT_CACHE_MAX_BYTES),
        unchecked_until: HashMap::new(),
        tx,
    };
    loop {
        let now = Instant::now();
        for key in in_turn(&state, |p| p.blocked_on.is_none() && p.not_before <= now) {
            fleetd_infra::dutyio::fold("editcheck", || fire(&mut state, &key));
        }
        let wait = state
            .pending
            .values()
            .filter(|p| p.blocked_on.is_none())
            .map(|p| p.not_before)
            .min()
            .map(|t| t.saturating_duration_since(now))
            .unwrap_or(Duration::from_secs(300))
            .clamp(Duration::from_millis(20), Duration::from_secs(30));
        match rx.recv_timeout(wait) {
            Ok(msg) => handle_msg(&mut state, msg),
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// Remove `(command, path)` from `state.in_flight` if its token matches `flight_id` (or `flight_id == 0`),
/// and unblock any pending entries that were deferred waiting for this check to finish.
pub(super) fn take_in_flight(state: &mut WorkerState, command: &str, path: &Path, flight_id: u64) -> Option<InFlight> {
    let check_key = (command.to_string(), path.to_path_buf());
    if !state.in_flight.get(&check_key).is_some_and(|f| flight_id == 0 || f.id == flight_id) {
        return None;
    }
    let flight = state.in_flight.remove(&check_key)?;
    for p in state.pending.values_mut() {
        if p.blocked_on.as_ref() == Some(&check_key) {
            p.blocked_on = None;
        }
    }
    Some(flight)
}

/// Deliver a cached verdict to `key`/`snap` (shared by `ready()` cache hits and `in_flight` waiter fan-out).
fn deliver_cached(
    state: &mut WorkerState,
    key: &Key,
    snap: &Snap,
    (command, path, root): (&str, &Path, &Path),
    hash: &str,
    cached: &CachedVerdict,
) {
    // A text put back to one found clean mends as a clean run does.
    let clean = !cached.findings.iter().any(|(file, _, _)| names_file(file, path, root));
    answered(state, Answered { command: command.to_string(), path: path.to_path_buf(), root: root.to_path_buf(), judged: true, clean, mends: clean, stopped: None, by: (key.clone(), snap.clone()) });
    if !cached.findings.is_empty() {
        append_findings(&snap.sd, &snap.untold(&cached.findings, path), path, Some(hash), command, cached.since);
        record_checked(snap, path, Some(hash), "errors", None, None);
        bump(snap, "cache_hit");
        bump(snap, "reported");
    } else {
        let told = tell_hint(snap, &cached.hints, path, root, Some(hash));
        record_checked(snap, path, Some(hash), "clean", told.first().map(|h| h.2.as_str()), None);
        bump(snap, "cache_hit");
    }
}

pub(super) fn handle_msg(state: &mut WorkerState, msg: Msg) {
    match msg {
        Msg::Schedule { key, mtime, len, mut snap } => {
            // A file an edit tool wrote stays one when a sweep names it too.
            if let Some(old) = state.pending.get_mut(&key) {
                snap.swept &= old.snap.swept;
                old.snap.swept = snap.swept;
            }
            // A sweep names the same text at every boundary: one already waiting to be asked again (or waiting on an
            // active in-flight check) keeps its state, or the budget would start over each time and never end.
            let asking = |p: &Pending| p.mtime == mtime && p.len == len && (p.attempts.asks + p.attempts.waits > 0 || p.queued.is_some() || p.blocked_on.is_some());
            if state.pending.get(&key).is_some_and(asking) {
                return;
            }
            state.pending.insert(
                key,
                Pending { mtime, len, not_before: Instant::now() + snap.knobs.quiet, forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap: *snap },
            );
        }
        Msg::Flush { global_dir, session } => {
            let sd = session_dir(&global_dir, &session);
            for p in state.pending.values_mut().filter(|p| p.attempts.asks == 0 && p.snap.global_dir == global_dir && p.snap.sd == sd) {
                p.not_before = Instant::now();
                p.forced = true;
            }
        }
        Msg::CacheVerdict { command, path, sha256, verdict } => {
            let vbytes = verdict_bytes(&verdict);
            state.content_checked.insert((command, path, sha256), verdict, vbytes);
            CONTENT_CACHE_ENTRIES.store(state.content_checked.len(), Ordering::Relaxed);
            CONTENT_CACHE_BYTES.store(state.content_checked.bytes(), Ordering::Relaxed);
        }
        Msg::ForgetVerdict { command, path, sha256 } => forget_cached(state, &command, &path, &sha256),
        Msg::Done { command, path, mtime, len, root, stuck, judged, mut rest, again, flight_id } => {
            let flight = take_in_flight(state, &command, &path, flight_id);
            let still_same = file_matches_meta(&path, mtime, len);
            let mut retry_scheduled = false;
            if let Some(again) = again.filter(|_| still_same) {
                let (key, attempts, snap) = *again;
                let not_before = Instant::now() + snap.knobs.ask_again;
                if Pending::later(state, key, mtime, len, not_before, attempts, snap.clone()) {
                    retry_scheduled = true;
                } else {
                    rest = Some(snap.knobs.rest);
                    if attempts.asks > 0 {
                        // The ask budget is spent after real asks: one row says the asking stopped, with the runs it took.
                        let why = format!("still not judged after {} runs", attempts.runs);
                        record_checked(&snap, &path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
                    }
                }
            }
            if let Some(pause) = rest {
                if state.resting.len() >= CHECKED_CACHE_CAP {
                    state.resting.clear();
                }
                state.resting.insert((command.clone(), path.clone()), (mtime, len, Instant::now() + pause));
            }
            if stuck {
                let now = Instant::now();
                if state.unchecked_until.len() >= COOLDOWN_CAP {
                    state.unchecked_until.retain(|_, until| *until > now);
                    if state.unchecked_until.len() >= COOLDOWN_CAP {
                        state.unchecked_until.clear();
                    }
                }
                state.unchecked_until.insert((command.clone(), root.clone()), now + STUCK_COOLDOWN);
            } else {
                state.unchecked_until.remove(&(command.clone(), root.clone()));
                // The checker ran here, so no cooldown — but a run that settled nothing for this file judged nothing either: its
                // bytes stay un-checked so the re-ask (and a later ask of the same bytes) still runs.
                if judged {
                    if state.checked.len() >= CHECKED_CACHE_CAP {
                        state.checked.clear();
                    }
                    state.checked.insert((command.clone(), path.clone()), (mtime, len));
                }
            }
            if let Some(flight) = flight {
                if judged && !flight.waiters.is_empty() && still_same {
                    let hash = flight.sha256.or_else(|| file_sha256_for_meta(&path, mtime, len));
                    if let Some(hash) = hash {
                        if let Some(cached) = state.content_checked.get(&(command.clone(), path.clone(), hash.clone())).cloned() {
                            for (w_key, w_snap) in flight.waiters {
                                deliver_cached(state, &w_key, &w_snap, (&command, &path, &root), &hash, &cached);
                            }
                        }
                    }
                } else if !judged && retry_scheduled && !flight.waiters.is_empty() {
                    for (w_key, w_snap) in flight.waiters {
                        let not_before = Instant::now() + w_snap.knobs.ask_again;
                        state.pending.entry(w_key).or_insert(Pending {
                            mtime: flight.mtime,
                            len: flight.len,
                            not_before,
                            forced: false,
                            attempts: Attempts::default(),
                            queued: None,
                            blocked_on: None,
                            snap: w_snap,
                        });
                    }
                }
            }
        }
        Msg::FlightEnded(flights) => {
            for (command, path, flight_id) in flights {
                let Some(flight) = take_in_flight(state, &command, &path, flight_id) else { continue };
                // Reached only when `Msg::Done` was never sent (thread panic or mid-run change): re-queue waiters if unchanged.
                if !flight.waiters.is_empty() && file_matches_meta(&path, flight.mtime, flight.len) {
                    for (w_key, w_snap) in flight.waiters {
                        state.pending.entry(w_key).or_insert(Pending {
                            mtime: flight.mtime,
                            len: flight.len,
                            not_before: Instant::now(),
                            forced: false,
                            attempts: Attempts::default(),
                            queued: None,
                            blocked_on: None,
                            snap: w_snap,
                        });
                    }
                }
            }
        }
        Msg::Answered(a) => answered(state, *a),
        Msg::HandOn { global_dir, reply } => {
            let _ = reply.send(owing(state, &global_dir));
        }
        Msg::Owed(owed) => requeue(state, owed.0, owed.1),
        Msg::Freed { seat, gate, slots } => {
            for _ in 0..slots {
                gate.release();
            }
            for key in in_turn(state, |p| p.blocked_on.is_none() && p.queued.is_some() && p.snap.seat == seat) {
                if gate.running.load(Ordering::SeqCst) >= gate.cap {
                    break;
                }
                fleetd_infra::dutyio::fold("editcheck", || fire(state, &key));
            }
        }
    }
}

/// The entries `wanted`, in the order they get a slot: those asked before (they collect work the checker has done
/// since), then what an edit tool wrote before what a sweep named, each the longest waiting first. Never key order,
/// which starved the same files behind every new edit.
pub(super) fn in_turn(state: &WorkerState, wanted: impl Fn(&Pending) -> bool) -> Vec<Key> {
    let mut turn: Vec<(bool, bool, Instant, &Key)> = state
        .pending
        .iter()
        .filter(|(_, p)| wanted(p))
        .map(|(k, p)| (p.attempts.asks == 0, p.snap.swept, p.queued.unwrap_or(p.not_before), k))
        .collect();
    turn.sort();
    turn.into_iter().map(|(_, _, _, k)| k.clone()).collect()
}

pub(super) const FILES: &str = "{files}";
/// The most files of one question; the checker takes no more.
pub(super) const FILES_MAX: usize = 20;
/// The line by which a checker asked about several files ends its word on one:
/// `file-checked: exit=N sha256=S path=FILE`.
pub(super) const FILE_CHECKED: &str = "file-checked:";
pub(super) const CHANGED_REASON: &str = "the file changed after the question; it is asked again";

/// How often the word of a run about several files is looked for.
pub(super) const FILE_CHECKED_EVERY: Duration = Duration::from_millis(250);

/// One file that is ready to be checked.
#[derive(Clone)]
pub(super) struct Asked {
    key: Key,
    attempts: Attempts,
    path: PathBuf,
    mtime: SystemTime,
    len: u64,
    root: PathBuf,
    command: String,
    queued: Option<Instant>,
    /// When the quiet window ended (or was flushed): a batch that took the file ahead of it waits this out.
    not_before: Instant,
    /// Monotonic token pairing this run with its `WorkerState::in_flight` entry.
    flight_id: u64,
    snap: Snap,
}

/// How far past its due time a per-file batch looks for company: a file whose quiet ends within the grace joins
/// the unit already forming, and the run waits that out — never past the seat's own quiet, so a fast-quiet site
/// keeps its pace. `{files}` questions keep the strict due-now rule: their protocol has no wait.
pub(super) const EACH_GRACE: Duration = Duration::from_secs(1);

/// The files that may go out in the question of `first`, in turn: due (or due within the per-file grace), of its
/// session and workspace, asked as often, and named by the same hand. A `{files}` command takes only same-crate
/// Rust files, whose compile it waits for anyway; any other command's files each run their own command inside the
/// one unit the batch becomes, so every file of the session and command that waits may join.
pub(super) fn beside(state: &WorkerState, first: &Asked) -> Vec<Key> {
    let rust = |path: &Path| path.extension().is_some_and(|ext| ext == "rs");
    let shared = first.command.contains(FILES);
    if first.attempts.alone || (shared && !rust(&first.path)) {
        return Vec::new();
    }
    let crate_of = |path: &Path| path.ancestors().skip(1).take(CHECKOUT_MAX_DEPTH).find(|dir| dir.join("Cargo.toml").is_file()).map(Path::to_path_buf);
    let now = Instant::now();
    let horizon = if shared { now } else { now + first.snap.knobs.quiet.min(EACH_GRACE) };
    let own = shared.then(|| crate_of(&first.path));
    let mut keys = in_turn(state, |p| p.blocked_on.is_none() && (p.not_before <= horizon || p.queued.is_some()) && !p.attempts.alone && p.attempts.runs == first.attempts.runs
        && p.snap.swept == first.snap.swept && p.snap.seat == first.snap.seat && p.snap.knobs.command == first.snap.knobs.command);
    keys.retain(|key| {
        let path = Path::new(&key.path);
        if key.session != first.key.session || key.global_dir != first.key.global_dir {
            return false;
        }
        if !shared {
            return true;
        }
        rust(path) && workspace_root(path) == first.root && (first.snap.swept || crate_of(path) == *own.as_ref().unwrap())
    });
    keys
}

/// One due entry, with the files that go out beside it: gate open? Then the check itself runs on its own thread so one
/// slow command never holds the worker (or the seat's other files) hostage.
pub(super) fn fire(state: &mut WorkerState, key: &Key) {
    let Some(first) = ready(state, key) else { return };
    if state.gates.len() >= GATES_CAP && !state.gates.contains_key(&first.snap.seat) {
        state.gates.retain(|_, g| g.running.load(Ordering::SeqCst) > 0);
    }
    let gate = Arc::clone(
        state
            .gates
            .entry(first.snap.seat.clone())
            .or_insert_with(|| Arc::new(Gate::new(first.snap.knobs.max_running))),
    );
    if !gate.try_take() {
        let Asked { key, attempts, path, mtime, len, queued, snap, .. } = first;
        let not_before = Instant::now() + snap.knobs.ask_again;
        let since = queued.unwrap_or_else(Instant::now);
        if Pending::wait(state, key.clone(), mtime, len, not_before, attempts, snap.clone()) {
            if let Some(waiting) = state.pending.get_mut(&key) {
                waiting.queued = Some(since);
            }
        } else {
            bump(&snap, "skipped");
            if attempts.waits > 0 {
                let why = format!("waited {} times for a free check slot", attempts.waits);
                record_checked(&snap, &path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
            }
        }
        return;
    }
    let others = beside(state, &first);
    // A `{files}` question holds its one slot for every file it names. Any other command's files each run their
    // own command inside the one unit they share, so each joined file holds a gate slot of its own — released as
    // its check ends — and never more join than the gate has room for: the bound on concurrent checks is exactly
    // what it was when every file spawned its own unit (goal/12: one transient unit per batch, not per file).
    let shared = first.command.contains(FILES);
    let mut taken = 0usize;
    if !shared {
        while taken < others.len().min(FILES_MAX - 1) && gate.try_take() {
            taken += 1;
        }
    }
    let limit = if shared { FILES_MAX } else { 1 + taken };
    let mut files = vec![first];
    for key in others {
        if files.len() == limit {
            break;
        }
        files.extend(ready(state, &key));
    }
    if !shared {
        for _ in files.len()..limit {
            gate.release();
        }
    }
    let mut flights = Vec::with_capacity(files.len());
    for file in &mut files {
        let id = SEQ.fetch_add(1, Ordering::Relaxed);
        file.flight_id = id;
        state.in_flight.insert(
            (file.command.clone(), file.path.clone()),
            InFlight {
                id,
                mtime: file.mtime,
                len: file.len,
                sha256: file.snap.content_sha256.clone(),
                leader: (file.key.global_dir.clone(), file.key.session.clone()),
                asked: (file.attempts, file.snap.clone()),
                waiters: Vec::new(),
            },
        );
        flights.push((file.command.clone(), file.path.clone(), id));
    }
    let snaps: Vec<Snap> = files.iter().map(|file| file.snap.clone()).collect();
    let (run_gate, run_tx, seat) = (Arc::clone(&gate), state.tx.clone(), snaps[0].seat.clone());
    // The slots this run holds: one for a `{files}` question or a lone file, one per file of a per-file batch.
    let slots = if shared { 1 } else { files.len() };
    let flights_err = flights.clone();
    if std::thread::Builder::new().name("editcheck-run".into()).spawn(move || {
        run_in_slot(seat, run_gate, run_tx.clone(), slots, |book| {
            let _flights = FlightGuard { flights, tx: run_tx.clone() };
            run_checks(files, &run_tx, book);
        });
    }).is_err() {
        for (command, path, id) in flights_err {
            let _ = take_in_flight(state, &command, &path, id);
        }
        for _ in 0..slots {
            gate.release();
        }
        for snap in &snaps {
            bump(snap, "skipped");
        }
    }
}

pub(super) fn suite_hint(snap: &mut Snap, path: &Path) {
    if snap.knobs.suite_hint.is_empty() {
        return;
    }
    let canon = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let Some((root, suite, line)) = cut_suite(&canon) else { return };
    let command = snap.knobs.suite_hint.replace("{suite}", &suite).replace("{root}", &quote(&root.to_string_lossy()));
    let words = format!("main runs this test in a tree that holds only the files its gate-suite line names; before you land, run it so: {command}");
    let hint: Hint = (canon.to_string_lossy().into_owned(), line, "suite".to_string(), words);
    if heard(&load_hint_state(&snap.sd).seen, &hint, &hint.3) {
        return;
    }
    append_hint(&snap.sd, &snap.seat, &hint, &hint.3, None, line_at(&canon, line).as_deref());
    snap.suite_hinted = true;
}

/// The checkout, the path in it and the line number of the `gate-suite:` line of a script that go/suites runs in a cut
/// tree: named as a test, with "gate-suite: <seconds> <pattern>" in its first 40 lines. A path the shell would read
/// as more than a name answers None.
pub(super) fn cut_suite(path: &Path) -> Option<(PathBuf, String, u64)> {
    let name = path.file_name()?.to_str()?;
    let (stem, ext) = name.split_once('.').unwrap_or((name, ""));
    let named = ext == "test.mjs"
        || matches!(ext, "" | "py" | "sh") && (stem.starts_with("test_") || stem.starts_with("test-") || stem.ends_with("-test") || stem.ends_with("_test"));
    if !named {
        return None;
    }
    let text = String::from_utf8(fleetd_infra::fs::read_regular(path).ok()?).ok()?;
    let (at, reach) = text.lines().take(40).enumerate().find_map(|(at, l)| {
        let rest = l.strip_prefix("# gate-suite: ").or_else(|| l.strip_prefix("// gate-suite: "))?;
        let (bound, tail) = rest.split_once(' ')?;
        if bound.is_empty() || bound.starts_with('0') || !bound.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        if tail.is_empty() || tail.starts_with(char::is_whitespace) {
            return None;
        }
        let trimmed = tail.trim();
        let reach = trimmed.strip_prefix("only ").unwrap_or(trimmed);
        (!reach.is_empty()).then_some((at, reach))
    })?;
    if reach == "always" {
        return None;
    }
    if path.components().any(|c| matches!(c, std::path::Component::ParentDir)) {
        return None;
    }
    let root = checkout(path)?;
    let suite = path.strip_prefix(root).ok()?.to_str()?;
    if !suite.bytes().all(|b| b.is_ascii_alphanumeric() || b"_./-".contains(&b)) {
        return None;
    }
    Some((root.to_path_buf(), suite.to_string(), at as u64 + 1))
}

/// The entry of `key`, taken out of the queue, when it is to be checked now: still quiet? unchanged since last verdict?
/// workspace cooled down? None: it was answered here, waits on, or is gone.
pub(super) fn ready(state: &mut WorkerState, key: &Key) -> Option<Asked> {
    let mut p = state.pending.remove(key)?;
    let path = PathBuf::from(&key.path);
    if is_home_repo_file(&path, &p.snap.environ) {
        return None;
    }
    let (mtime, len) = match std::fs::metadata(&path).and_then(|m| Ok((m.modified()?, m.len()))) {
        Ok((mtime, len)) if !p.forced && (mtime != p.mtime || len != p.len) => {
            // Touched since it was scheduled (an edit the hook never saw, or a rewrite): the quiet window restarts.
            p.snap.new_text();
            state.pending.insert(key.clone(), Pending { mtime, len, not_before: Instant::now() + p.snap.knobs.quiet, forced: false, attempts: Attempts::default(), queued: None, blocked_on: None, snap: p.snap });
            return None;
        }
        Ok(pair) => pair,
        // Deleted before its check: nothing to check, nothing to count.
        Err(_) => return None,
    };
    let same_meta = mtime == p.mtime && len == p.len;
    // A file to be asked again that changed since is its new edit's to check, seen by the hook or not.
    if p.attempts.asks > 0 && !same_meta {
        return None;
    }
    if p.attempts.asks == 0 && p.attempts.waits == 0 && p.queued.is_none() {
        suite_hint(&mut p.snap, &path);
    }
    if p.snap.knobs.command.is_empty() {
        return None;
    }
    let command = if p.snap.knobs.command == AUTO_COMMAND {
        auto_command(&path, p.snap.environ.get("PATH").map(String::as_str))?
    } else {
        p.snap.knobs.command.clone()
    };
    let check_key = (command.clone(), path.clone());
    if state.checked.get(&check_key) == Some(&(mtime, len)) {
        return None;
    }
    if let Some(flight) = state.in_flight.get_mut(&check_key) {
        if flight.mtime == mtime && flight.len == len {
            if (key.global_dir.as_path(), key.session.as_str()) != (flight.leader.0.as_path(), flight.leader.1.as_str()) {
                if let Some((_, existing)) = flight.waiters.iter_mut().find(|(k, _)| k.global_dir == key.global_dir && k.session == key.session) {
                    existing.swept &= p.snap.swept;
                } else if flight.waiters.len() < INFLIGHT_WAITERS_CAP {
                    flight.waiters.push((key.clone(), p.snap));
                }
            }
        } else {
            p.mtime = mtime;
            p.len = len;
            p.blocked_on = Some(check_key);
            state.pending.insert(key.clone(), p);
        }
        return None;
    }
    let resting = |&(m, l, until): &(SystemTime, u64, Instant)| m == mtime && l == len && Instant::now() < until;
    if p.attempts.asks == 0 && state.resting.get(&check_key).is_some_and(resting) {
        return None;
    }
    // The same unchanged file asked again after an unjudged run or a wait keeps the SHA-256 of its first attempt.
    let known = p.snap.content_sha256.clone().filter(|_| same_meta && (p.attempts.asks > 0 || p.attempts.waits > 0 || p.queued.is_some()));
    let sha256 = known.or_else(|| file_sha256_for_meta(&path, mtime, len));
    let root = workspace_root(&path);
    if let Some(ref hash) = sha256 {
        let content_key = (command.clone(), path.clone(), hash.clone());
        if let Some(cached) = state.content_checked.get(&content_key).cloned() {
            if state.checked.len() >= CHECKED_CACHE_CAP {
                state.checked.clear();
            }
            state.checked.insert(check_key, (mtime, len));
            deliver_cached(state, key, &p.snap, (&command, &path, &root), hash, &cached);
            return None;
        }
    }
    // Preserve the computed SHA-256 across busy-gate and cooldown wait retries (and for `record_checked` if waits exhaust).
    p.snap.content_sha256 = sha256.clone();
    let cooldown_key = (command.clone(), root.clone());
    // The cooldown holds back new edits; a file already asked has its own clock and count.
    let cooling = state.unchecked_until.get(&cooldown_key).copied().filter(|until| p.attempts.asks == 0 && Instant::now() < *until);
    if let Some(until) = cooling {
        let snap = p.snap.clone();
        if !Pending::wait(state, key.clone(), mtime, len, until, p.attempts, p.snap) {
            bump(&snap, "skipped");
            if p.attempts.waits > 0 {
                let why = format!("waited {} times out a cooling workspace", p.attempts.waits);
                record_checked(&snap, &path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
            }
        }
        return None;
    }
    Some(Asked { key: key.clone(), attempts: p.attempts, path, mtime, len, root, command, queued: p.queued, not_before: p.not_before, flight_id: 0, snap: p.snap })
}

/// The gate slots one check run holds, handed back one at a time: a per-file batch frees each file's slot as its
/// check inside the shared unit ends, so a slow file never holds the slots of the ones already answered.
pub(super) struct SlotBook {
    gate: Arc<Gate>,
    seat: String,
    tx: Sender<Msg>,
    left: Arc<AtomicUsize>,
}

impl SlotBook {
    /// One held slot back, mid-run: the worker frees it and hands it on like a finished run's.
    fn free_one(&self) {
        if self.left.fetch_sub(1, Ordering::SeqCst) == 0 {
            self.left.fetch_add(1, Ordering::SeqCst);
            return;
        }
        if self
            .tx
            .send(Msg::Freed { seat: self.seat.clone(), gate: Arc::clone(&self.gate), slots: 1 })
            .is_err()
        {
            self.gate.release();
        }
    }
}

pub(super) struct FreedOnDrop {
    seat: String,
    gate: Option<Arc<Gate>>,
    left: Arc<AtomicUsize>,
    tx: Sender<Msg>,
}

impl Drop for FreedOnDrop {
    fn drop(&mut self) {
        let left = self.left.swap(0, Ordering::SeqCst);
        if left == 0 {
            return;
        }
        if let Some(gate) = self.gate.take() {
            if self
                .tx
                .send(Msg::Freed { seat: std::mem::take(&mut self.seat), gate: Arc::clone(&gate), slots: left })
                .is_err()
            {
                for _ in 0..left {
                    gate.release();
                }
            }
        }
    }
}

/// RAII drop guard ensuring `WorkerState::in_flight` entries are always cleared when a check thread exits,
/// errors, or panics — dropped before [`FreedOnDrop`] releases the gate slot.
pub(super) struct FlightGuard {
    pub(super) flights: Vec<(String, PathBuf, u64)>,
    pub(super) tx: Sender<Msg>,
}

impl Drop for FlightGuard {
    fn drop(&mut self) {
        let flights = std::mem::take(&mut self.flights);
        if !flights.is_empty() {
            let _ = self.tx.send(Msg::FlightEnded(flights));
        }
    }
}

pub(super) fn run_in_slot(seat: String, gate: Arc<Gate>, tx: Sender<Msg>, slots: usize, f: impl FnOnce(&SlotBook)) {
    let left = Arc::new(AtomicUsize::new(slots));
    let book = SlotBook { gate: Arc::clone(&gate), seat: seat.clone(), tx: tx.clone(), left: Arc::clone(&left) };
    let _freed = FreedOnDrop { seat, gate: Some(gate), left, tx };
    fleetd_infra::dutyio::fold("editcheck-run", || f(&book));
}

/// What the command said of one file: its exit code and lines.
pub(super) struct Said {
    code: Option<i32>,
    text: String,
    /// The bytes the checker read, where it names them.
    sha256: Option<String>,
}

pub(super) type Ran = Result<Said, String>;

/// Quotes that stand right around it are taken for its own; else an odd number of `"` before it says that it stands
/// inside such a pair.
pub(super) fn with_file(command: &str, path: &str) -> String {
    const FILE: &str = "{file}";
    let (mut out, mut from) = (String::new(), 0);
    while let Some(at) = command[from..].find(FILE).map(|at| at + from) {
        let (before, after) = (&command[from..at], &command[at + FILE.len()..]);
        from = at + FILE.len();
        if let Some(mark) = ['"', '\''].into_iter().find(|mark| before.ends_with(*mark) && after.starts_with(*mark)) {
            out.push_str(&before[..before.len() - mark.len_utf8()]);
            out.push_str(&quote(path));
            from += mark.len_utf8();
            continue;
        }
        out.push_str(before);
        if command[..at].matches('"').count() % 2 == 0 {
            out.push_str(&quote(path));
        } else {
            for c in path.chars() {
                if matches!(c, '$' | '`' | '"' | '\\') {
                    out.push('\\');
                }
                out.push(c);
            }
        }
    }
    out + &command[from..]
}

/// `sh -c` the command of `files` with `{ask}`, `{file}` and `{files}` expanded, the seat's environment, `timeout_s`
/// bound, its output kept or written to `out`. Runs through `fleetd_infra::child::capped_in_slice` under
/// `fleetd.check_slice` so timeouts kill the whole control group/process group and check I/O bills to check children
/// instead of the resident.
pub(super) fn run_command(files: &[Asked], out: Option<&Path>) -> Ran {
    let (first, snap) = (&files[0], &files[0].snap);
    let quoted: Vec<String> = files.iter().map(|file| quote(&file.key.path)).collect();
    let mut cmd = first.command.replace("{ask}", &first.attempts.runs.to_string()).replace(FILES, &quoted.join(" "));
    cmd = with_file(&cmd, &first.key.path);
    if let Some(out) = out {
        cmd = format!("exec >{}\n{cmd}", quote(&out.to_string_lossy()));
    }
    let dir = first.path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = snap
        .environ
        .iter()
        .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)))
        .collect();
    let args = [std::ffi::OsString::from("-c"), std::ffi::OsString::from(&cmd)];
    let opts = fleetd_infra::child::CheckSliceOpts {
        slice: &snap.knobs.check_slice,
        label: "editcheck",
        cwd: &dir,
        env: fleetd_infra::child::IsolatedEnv::Exact(&env),
        stdin: None,
        timeout: snap.knobs.timeout,
        cap: EDITCHECK_OUTPUT_CAP,
        policy: snap.knobs.check_slice_policy,
    };
    let ran = fleetd_infra::child::capped_in_slice(std::ffi::OsStr::new("sh"), &args, &opts).map_err(|e| format!("the command did not run: {e:?}"))?;
    Ok(Said { code: ran.code(), text: format!("{}\n{}", ran.out_text(), ran.err_text()), sha256: None })
}

/// Write the script a per-file batch's one unit runs: every file's own command, expanded as [`run_command`] expands
/// a lone one, started together in the directory its own unit would have used, its output kept in `cap-N` and its
/// exit in `st-N` under the batch's tag — one file's pair per file, in order. Returns the script and tag.
pub(super) fn each_script(files: &[Asked]) -> std::io::Result<(PathBuf, String)> {
    let snap = &files[0].snap;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tag = format!("editcheck-each-{}-{seq}", std::process::id());
    let script = snap.sd.join(format!("{tag}.sh"));
    // The files of one unit, named for a checker that judges them in one run and tells each its own part
    // (checks/editbatch.go).
    let batch = snap.sd.join(format!("{tag}.batch"));
    let mut sh = format!("#!/bin/sh\nexport FLEET_EDIT_BATCH={}\n", quote(&batch.to_string_lossy()));
    let named: Vec<&str> = files.iter().map(|file| file.key.path.as_str()).collect();
    for (at, file) in files.iter().enumerate() {
        let cap = snap.sd.join(format!("{tag}.cap-{at}"));
        let st = snap.sd.join(format!("{tag}.st-{at}"));
        let cwd = file.path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
        let own = quote(&file.key.path);
        let cmd = with_file(&file.command.replace("{ask}", &file.attempts.runs.to_string()).replace(FILES, &own), &file.key.path);
        sh.push_str(&format!(
            "{{ ( cd {} && sh -c {} ) >{} 2>&1; printf '%s\\n' \"$?\" >{}; }} &\n",
            quote(&cwd.to_string_lossy()),
            quote(&cmd),
            quote(&cap.to_string_lossy()),
            quote(&st.to_string_lossy()),
        ));
    }
    // The pairs stay until the watcher has read them: the last finisher's would otherwise be swept before its poll.
    sh.push_str("wait\n");
    std::fs::create_dir_all(&snap.sd)?;
    std::fs::write(&batch, named.join("\n"))?;
    std::fs::write(&script, sh).map(|()| (script, tag))
}

/// The one unit a per-file batch becomes: `sh` on the script [`each_script`] wrote, under the seat's environment,
/// `timeout_s` bound and `fleetd.check_slice` isolation exactly as a lone file's [`run_command`].
pub(super) fn run_each(files: &[Asked], script: &Path) -> Ran {
    let snap = &files[0].snap;
    let dir = files[0].path.parent().map(Path::to_path_buf).unwrap_or_else(|| PathBuf::from("/"));
    let env: Vec<(std::ffi::OsString, std::ffi::OsString)> = snap
        .environ
        .iter()
        .map(|(k, v)| (std::ffi::OsString::from(k), std::ffi::OsString::from(v)))
        .collect();
    let args = [std::ffi::OsString::from(script)];
    let opts = fleetd_infra::child::CheckSliceOpts {
        slice: &snap.knobs.check_slice,
        label: "editcheck",
        cwd: &dir,
        env: fleetd_infra::child::IsolatedEnv::Exact(&env),
        stdin: None,
        timeout: snap.knobs.timeout,
        cap: EDITCHECK_OUTPUT_CAP,
        policy: snap.knobs.check_slice_policy,
    };
    let ran = fleetd_infra::child::capped_in_slice(std::ffi::OsStr::new("sh"), &args, &opts);
    let _ = std::fs::remove_file(script);
    ran.map(|ran| Said { code: ran.code(), text: format!("{}\n{}", ran.out_text(), ran.err_text()), sha256: None })
        .map_err(|e| format!("the command did not run: {e:?}"))
}

/// The per-file batch's watcher: each job leaves `st-N` — its exit — only once `cap-N` — its whole output — is
/// complete, so a file is told and its gate slot freed the moment its own command ends, never on a sibling's. A
/// file whose pair never lands (its job died before writing) is left untold for the re-ask alone, as before.
pub(super) fn tell_each(files: &[Asked], sd: &Path, tag: &str, ended: &std::sync::atomic::AtomicBool, when: (Instant, SystemTime), tx: &Sender<Msg>, book: &SlotBook) -> (Vec<Option<i32>>, String) {
    let mut told = vec![None; files.len()];
    let scan = |told: &mut Vec<Option<i32>>| {
        for (at, file) in files.iter().enumerate() {
            if told[at].is_some() {
                continue;
            }
            // fail-open-allow: no st yet is a check still running; the sweep after `ended` leaves it untold, and the
            // tail asks it again alone — the same answer an unread word file gives a `{files}` question.
            let Some(code) = fleetd_infra::fs::read_no_follow_meta(&sd.join(format!("{tag}.st-{at}")), 32, false)
                .ok()
                .and_then(|(said, ..)| String::from_utf8(said).ok()?.trim().parse::<i32>().ok())
            else {
                continue;
            };
            let text = fleetd_infra::fs::read_no_follow_meta(&sd.join(format!("{tag}.cap-{at}")), EDITCHECK_OUTPUT_CAP as u64, false)
                .ok()
                .map(|(bytes, ..)| String::from_utf8_lossy(&bytes).into_owned())
                .unwrap_or_default();
            told[at] = Some(code);
            tell_part(file.clone(), Said { code: Some(code), text, sha256: None }, when, tx);
            book.free_one();
        }
    };
    loop {
        scan(&mut told);
        if ended.load(Ordering::SeqCst) {
            // The unit is done: no pair can still land, and this sweep catches a read torn on the last poll.
            scan(&mut told);
            return (told, String::new());
        }
        std::thread::sleep(FILE_CHECKED_EVERY);
    }
}

/// Run the check of `files`. Several are each told as soon as the checker ends its word on them, so that none waits
/// for another's; one it has no word on is asked again alone. A `{files}` question is the checker's own protocol over
/// its one command; any other command's files each run their own inside the one unit the batch became, a file's gate
/// slot going back (`book`) as its word lands.
pub(super) fn run_checks(files: Vec<Asked>, tx: &Sender<Msg>, book: &SlotBook) {
    // A file that joined ahead of its quiet's end holds the unit until then — never past the grace `beside` set. One
    // that waited out a busy gate or a cooling workspace (`queued`) is already late whatever its retry clock says.
    if let Some(until) = files.iter().filter(|file| file.queued.is_none()).map(|file| file.not_before).max() {
        let now = Instant::now();
        if until > now {
            std::thread::sleep(until - now);
        }
    }
    let when = (Instant::now(), SystemTime::now());
    let shared = files[0].command.contains(FILES);
    /// What a run about several keeps its word in: the checker's own file for a `{files}` question, the batch's
    /// script (with its tag) for any other command's files.
    enum Together {
        Word(PathBuf, std::fs::File),
        Each(PathBuf, String),
    }
    let together = (files.len() > 1).then(|| {
        if shared {
            let out = files[0].snap.sd.join(format!("editcheck-run-{}-{}.out", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed)));
            std::fs::create_dir_all(&files[0].snap.sd)
                .and_then(|()| std::fs::File::options().read(true).write(true).create(true).truncate(true).open(&out))
                .map(|word| Together::Word(out, word))
        } else {
            each_script(&files).map(|(script, tag)| Together::Each(script, tag))
        }
    });
    let together = match together {
        Some(Ok(together)) => together,
        // No place for its word on each: one after the other.
        _ => {
            let total = files.len();
            for (idx, file) in files.into_iter().enumerate() {
                let ran = run_command(std::slice::from_ref(&file), None);
                run_check(file, ran, when, tx);
                if !shared && idx + 1 < total {
                    book.free_one();
                }
            }
            return;
        }
    };
    let (mut word, each, out) = match together {
        Together::Word(out, word) => (Some(word), None, Some(out)),
        Together::Each(script, tag) => (None, Some((script, tag)), None),
    };
    let ended = std::sync::atomic::AtomicBool::new(false);
    let (ran, told) = std::thread::scope(|scope| {
        let told = scope.spawn(|| {
            fleetd_infra::dutyio::fold("editcheck-run", || match word.take() {
                Some(word) => tell_as_it_comes(&files, word, &ended, when, tx),
                None => tell_each(&files, &files[0].snap.sd, &each.as_ref().unwrap().1, &ended, when, tx, book),
            })
        });
        let ran = match &each {
            Some((script, _)) => run_each(&files, script),
            None => run_command(&files, out.as_deref()),
        };
        ended.store(true, Ordering::SeqCst);
        (ran, told.join())
    });
    if let Some((_, tag)) = &each {
        for at in 0..files.len() {
            let _ = std::fs::remove_file(files[0].snap.sd.join(format!("{tag}.cap-{at}")));
            let _ = std::fs::remove_file(files[0].snap.sd.join(format!("{tag}.st-{at}")));
            let _ = std::fs::remove_file(files[0].snap.sd.join(format!("{tag}.batch.{at}")));
            let _ = std::fs::remove_file(files[0].snap.sd.join(format!("{tag}.batch.{at}.alone")));
        }
        for end in ["batch", "batch.lock"] {
            let _ = std::fs::remove_file(files[0].snap.sd.join(format!("{tag}.{end}")));
        }
    }
    if let Some(out) = out {
        let _ = std::fs::remove_file(&out);
    }
    let Ok((told, mut rest)) = told else { return };
    let failed = ran.map(|said| rest.push_str(&said.text)).err();
    for (file, told) in files.into_iter().zip(told) {
        // What the command said after the checker's words, of this file.
        let more: String = rest.lines()
            .filter(|line| parse_anchor_line(line).or_else(|| parse_paren_line(line)).is_some_and(|(named, ..)| names_file(&named, &file.path, &file.root)))
            .flat_map(|line| [line, "\n"]).collect();
        match (told, &failed) {
            (None, Some(why)) => run_check(file, Err(why.clone()), when, tx),
            (None, None) => {
                let Asked { key, attempts, path, mtime, len, root, command, snap, flight_id, .. } = file;
                let again = Some(Box::new((key, Attempts { alone: true, ..attempts }, snap)));
                let _ = tx.send(Msg::Done { command, path, mtime, len, root, stuck: false, judged: false, rest: None, again, flight_id });
            }
            (Some(_), _) if more.is_empty() || !file_matches_meta(&file.path, file.mtime, file.len) => {}
            (Some(0), _) => run_check(file, Ok(Said { code: Some(0), text: more, sha256: None }), when, tx),
            (Some(_), _) => append_findings(&file.snap.sd, &parse_output(&more).0, &file.path, file.snap.content_sha256.as_deref(), &file.command, when.1),
        }
    }
}

/// Follow the output of a run about `files` until it `ended`, and tell each file's part as its [`FILE_CHECKED`] line
/// comes. The exit code each was told with, and the lines after the last of them.
pub(super) fn tell_as_it_comes(files: &[Asked], out: std::fs::File, ended: &std::sync::atomic::AtomicBool, when: (Instant, SystemTime), tx: &Sender<Msg>) -> (Vec<Option<i32>>, String) {
    use std::io::BufRead;
    let mut told = vec![None; files.len()];
    let (mut own, mut line) = (String::new(), Vec::new());
    let mut out = std::io::BufReader::new(out);
    loop {
        let last = ended.load(Ordering::SeqCst);
        while out.read_until(b'\n', &mut line).is_ok_and(|read| read > 0) {
            if line.last() != Some(&b'\n') && !last {
                break;
            }
            let said = String::from_utf8_lossy(&std::mem::take(&mut line)).into_owned();
            let Some(end) = said.strip_prefix(FILE_CHECKED) else {
                if own.len() < EDITCHECK_OUTPUT_CAP {
                    own.push_str(&said);
                }
                continue;
            };
            let text = std::mem::take(&mut own);
            let Some((facts, path)) = end.trim_end().split_once(" path=") else { continue };
            let fact = |name: &str| facts.split_whitespace().find_map(|word| word.strip_prefix(name)?.strip_prefix('='));
            let Some(exit) = fact("exit").and_then(|exit| exit.parse::<i32>().ok()) else { continue };
            if let Some(at) = files.iter().position(|file| file.key.path.escape_debug().to_string() == path).filter(|at| told[*at].is_none()) {
                told[at] = Some(exit);
                tell_part(files[at].clone(), Said { code: Some(exit), text, sha256: fact("sha256").filter(|sha| *sha != "-").map(str::to_string) }, when, tx);
            }
        }
        if last {
            return (told, own);
        }
        std::thread::sleep(FILE_CHECKED_EVERY);
    }
}

/// One file's part of a run about several, unless it is of other bytes than those asked about, or than those there
/// now: then the file is asked again.
pub(super) fn tell_part(mut file: Asked, said: Said, when: (Instant, SystemTime), tx: &Sender<Msg>) {
    let asked = file.snap.content_sha256.as_ref();
    if file_matches_meta(&file.path, file.mtime, file.len) && said.sha256.as_ref().zip(asked).is_none_or(|(read, asked)| read == asked) {
        return run_check(file, Ok(said), when, tx);
    }
    record_checked(&file.snap, &file.path, asked.map(String::as_str), "held", None, Some(CHANGED_REASON));
    let _ = tx.send(Msg::FlightEnded(vec![(file.command.clone(), file.path.clone(), file.flight_id)]));
    if let Ok((mtime, len)) = std::fs::metadata(&file.path).and_then(|m| Ok((m.modified()?, m.len()))) {
        file.snap.new_text();
        let _ = tx.send(Msg::Schedule { key: file.key, mtime, len, snap: Box::new(file.snap) });
    }
}

/// What a run said of one file, parsed for `file:line[:col]` errors, told and kept. Enqueues [`Msg::Done`] before
/// updating counters so any observer waiting on counters sees the cache/cooldown state deterministically ahead of
/// follow-ups.
pub(super) fn run_check(file: Asked, said: Ran, (began, since): (Instant, SystemTime), tx: &Sender<Msg>) {
    let Asked { key, attempts, path, mtime, len, root, command, mut snap, flight_id, .. } = file;
    snap.knobs.command = command;
    let (snap, path) = (&snap, path.as_path());
    let next_attempts = Attempts { runs: attempts.runs + 1, ..attempts };
    let send_done = |stuck: bool, judged: bool, rest: bool, again: Option<Snap>| {
        let _ = tx.send(Msg::Done {
            command: snap.knobs.command.clone(),
            path: path.to_path_buf(),
            mtime,
            len,
            root: root.clone(),
            stuck,
            judged,
            rest: rest.then_some(snap.knobs.rest),
            again: again.map(|snap| Box::new((key.clone(), next_attempts, snap))),
            flight_id,
        });
    };
    let Said { code, text, .. } = match said {
        Ok(said) => said,
        Err(why) => {
            note_check(snap, false, || why.clone());
            record_checked(snap, path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
            send_done(true, false, false, None);
            bump(snap, "unchecked");
            return;
        }
    };
    let (findings, hints) = parse_output(&text);
    if (!findings.is_empty() || code != Some(0)) && !hints.is_empty() && file_matches_meta(path, mtime, len) {
        keep_hints(snap, &hints, path, &root);
    }
    let names_this = |findings: &[Finding]| findings.iter().any(|(file, _, _)| names_file(file, path, &root));
    let answered = names_this(&findings);
    let stop_asking = output_has_gap(&text, &snap.knobs.final_gaps)
        || (attempts.runs >= 1 && output_has_gap(&text, &snap.knobs.once_more_gaps));
    let not_yet = code == Some(2) || text.lines().any(|l| l.trim().starts_with("gap:"));
    let settled = code == Some(0) || (answered && (!not_yet || stop_asking));
    let again = !settled && not_yet && !stop_asking;
    // A cancelled run is no run at all: it answers for nothing and settles nothing.
    if code != Some(130) {
        note_check(snap, settled || answered, || match findings.first() {
            Some((file, line, msg)) => format!("{file}:{line}: {msg}"),
            None => {
                let said = text.lines().map(str::trim).find(|l| !l.is_empty());
                format!("exit {:?}: {}", code, said.unwrap_or("no output"))
            }
        });
    }
    if !answered && !findings.is_empty() && code == Some(101) {
        bump(snap, "elsewhere");
    }
    // What the earlier runs of this text said of it stands beside a run that has nothing more to say.
    let clean_word = if names_this(&snap.told) { "errors" } else { "clean" };
    let elsewhere = !answered && output_has_gap(&text, &BTreeSet::from([STOPPED_GAP.to_string()]));
    let tell_stopped = |judged: bool| {
        let still_same = file_matches_meta(path, mtime, len);
        let clean = still_same && code == Some(0) && !answered;
        let stopped = (elsewhere && still_same).then(|| {
            let named = text.lines().find_map(|l| l.trim().strip_prefix("blocking_file:")).map(str::trim);
            let blocker = named.filter(|f| !f.is_empty()).and_then(|f| checkout(path).map(|top| top.join(f)));
            Box::new(Stopped { key: key.clone(), mtime, len, at: Instant::now(), root: root.clone(), blocker, woken: BTreeSet::new(), snap: snap.clone() })
        });
        let _ = tx.send(Msg::Answered(Box::new(Answered {
            command: snap.knobs.command.clone(),
            path: path.to_path_buf(),
            root: root.clone(),
            judged,
            clean,
            mends: clean || (elsewhere && still_same),
            stopped,
            by: (key.clone(), snap.clone()),
        })));
    };
    if findings.is_empty() {
        // Exit 2 is the checker's own "not checked"; a timeout or an unparseable failure reads the same to the seat.
        let unchecked = code != Some(0);
        if !unchecked {
            let still_same = file_matches_meta(path, mtime, len);
            let told = if still_same { tell_hint(snap, &hints, path, &root, snap.content_sha256.as_deref()) } else { Vec::new() };
            other_lane_note(&snap.global_dir, snap, path, 1800);
            // The run may have read the text that came after the one asked about: it says nothing of that one.
            let (word, why) = if still_same { (clean_word, None) } else { ("held", Some(CHANGED_REASON)) };
            record_checked(snap, path, snap.content_sha256.as_deref(), word, told.first().map(|h| h.2.as_str()), why);
            if let Some(sha256) = snap.content_sha256.as_ref().filter(|_| still_same) {
                let mut cached_hints = told;
                for h in &hints {
                    if names_file(&h.0, path, &root)
                        && !cached_hints.iter().any(|t| t.1 == h.1 && t.2 == h.2 && t.3 == h.3)
                    {
                        cached_hints.push(h.clone());
                    }
                }
                cached_hints.truncate(NOTE_MAX);
                let _ = tx.send(Msg::CacheVerdict {
                    command: snap.knobs.command.clone(),
                    path: path.to_path_buf(),
                    sha256: sha256.clone(),
                    verdict: CachedVerdict { since, findings: snap.told.to_vec(), hints: cached_hints },
                });
            }
        } else {
            let why = not_checked_reason(&text, code);
            record_checked(snap, path, snap.content_sha256.as_deref(), "not_checked", None, Some(&why));
        }
        // Killed silent is a cannot-run too: the wrapper's own death reads as no code, a timeout as 124, and a child
        // the kernel killed — a segfault, an out-of-memory kill — as the shell's 128+signal report, none with a word.
        let stuck = unchecked
            && (matches!(code, Some(126 | 127))
                || (text.trim().is_empty() && code.is_none_or(|c| c == 124 || (129..=192).contains(&c)))
                || output_has_gap(&text, &STUCK_GAPS.map(str::to_string).into()));
        send_done(stuck, !unchecked, unchecked && stop_asking, again.then(|| snap.clone()));
        tell_stopped(!unchecked);
        bump(snap, "ran");
        if unchecked {
            bump(snap, "unchecked");
        }
        return;
    }
    let still_same = file_matches_meta(path, mtime, len);
    // Errors of a change the agent has since gone on with: nothing told or cached, the same ask runs once more as
    // soon as the file is quiet.
    if still_same && attempts.asks < snap.knobs.ask_again_max && hold(&snap.sd, path, began, findings.iter().map(|f| f.2.as_str())) {
        record_checked(snap, path, snap.content_sha256.as_deref(), "held", None, Some(HELD_REASON));
        let mut soon = snap.clone();
        soon.knobs.ask_again = snap.knobs.quiet;
        let _ = tx.send(Msg::Done {
            command: snap.knobs.command.clone(),
            path: path.to_path_buf(),
            mtime,
            len,
            root,
            stuck: false,
            judged: false,
            rest: None,
            again: Some(Box::new((key, attempts, soon))),
            flight_id,
        });
        bump(snap, "ran");
        return;
    }
    let ledger_outcome = if answered {
        "errors"
    } else if code == Some(0) {
        clean_word
    } else {
        "not_checked"
    };
    let why = (ledger_outcome == "not_checked").then(|| not_checked_reason(&text, code));
    record_checked(snap, path, snap.content_sha256.as_deref(), ledger_outcome, None, why.as_deref());
    let fresh = snap.untold(&findings, path);
    let mut so_far = snap.clone();
    if still_same {
        append_findings(&snap.sd, &fresh, path, snap.content_sha256.as_deref(), &snap.knobs.command, since);
        // Only what stands in this text enters `told` (and thus `clean_word` / `CachedVerdict` on clean retry);
        // foreign findings enter `told_elsewhere` with their file's mtime so unchanged retries do not re-append them
        // while a changed foreign file (whose old row delivery may have dropped) is told anew.
        let of_this = fresh.iter().filter(|found| names_this(std::slice::from_ref(found)));
        so_far.told = Arc::new(snap.told.iter().chain(of_this).take(NOTE_MAX * 4).cloned().collect());
        let foreign: Vec<(Finding, Option<SystemTime>)> = fresh
            .iter()
            .filter(|found| !names_this(std::slice::from_ref(found)))
            .map(|found| (found.clone(), named_mtime(&found.0, path)))
            .collect();
        if !foreign.is_empty() {
            let mut next_elsewhere: Vec<(Finding, Option<SystemTime>)> = snap
                .told_elsewhere
                .iter()
                .filter(|(old, _)| !foreign.iter().any(|(new, _)| new == old))
                .cloned()
                .collect();
            next_elsewhere.extend(foreign);
            next_elsewhere.truncate(NOTE_MAX * 4);
            so_far.told_elsewhere = Arc::new(next_elsewhere);
        }
        if settled {
            if let Some(sha256) = snap.content_sha256.as_ref() {
                let _ = tx.send(Msg::CacheVerdict {
                    command: snap.knobs.command.clone(),
                    path: path.to_path_buf(),
                    sha256: sha256.clone(),
                    verdict: CachedVerdict {
                        since,
                        findings: snap.told.iter().chain(&fresh).take(NOTE_MAX * 4).cloned().collect(),
                        hints: Vec::new(),
                    },
                });
            }
        }
    }
    // Findings mean the checker answered, so nothing waits. `again` still re-asks exit 2, and an unsettled run is no
    // verdict for these bytes, so it is not judged and marks nothing checked.
    send_done(false, settled, !settled && stop_asking, again.then_some(so_far));
    tell_stopped(settled);
    bump(snap, "ran");
    if still_same {
        if !fresh.is_empty() {
            bump(snap, "reported");
        }
        let _ = fleetd_seats::toolmix::note_check(&snap.global_dir, &snap.mix, &snap.seat, now_epoch());
    }
}

