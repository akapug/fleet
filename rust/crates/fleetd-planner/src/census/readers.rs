use super::census::*;

/// Bind the existing complete census to the Rest reader; the front connects the two duties. A rest ends a harness, so each
/// read looks at the process table anew ([`Census::look_again`]).
pub fn rest_reader(global: &Path) -> fleetd_seats::atrest::LiveSubagents {
    let (global, census) = (global.to_path_buf(), std::sync::Mutex::new(Census::default()));
    std::sync::Arc::new(move |session, path, budget| {
        if !(0.0..=3600.0).contains(&budget) {
            return Err("the Rest census budget is out of range".into());
        }
        let mut knobs = Knobs::of(&Settings::load(&global).map_err(|why| format!("settings unread ({why})"))?)
            // The spawn door's lane reservations are the door's, not the rest census's: a rest leaves a launch's take alone.
            .reserve_off();
        knobs.count_budget_s = budget;
        let now = fleetd_infra::time::UtcTimestamp::now().ok_or("the clock did not read")?.as_unix_f64();
        let payload = json!({"session_id": session, "transcript_path": path});
        let mut census = census.lock().map_err(|_| "the Rest census is poisoned")?;
        census.look_again().map_err(|why| format!("the process table did not list ({why})"))?;
        let got = census.live(&payload, None, now, &knobs);
        got["live"].as_u64().ok_or_else(|| got["why"]["how"].as_str().unwrap_or("the census did not read").to_owned())
    })
}

/// `fleet seat helpers`' one read for every program: the RUNNING helpers of the seat `record` names, whose processes are
/// `pids`, one JSON object each - `{id, label, act, age_s, state}`. `act` is its last act in its own words (never the raw
/// command), `age_s` the seconds since its newest stamp, `state` what it waits for. The conversations are the ones the
/// helper count ([`helper_census_with_carried`]) reads. Err names what did not read, never an empty list.
pub fn helpers_of(global: &Path, record: &Map<String, Value>, pids: &[i32], proc_root: &Path) -> Result<Vec<Value>, String> {
    if fleetd_seats::census::remote_node(&Value::Object(record.clone())).is_some() {
        return Err("seat runs on a remote node".into());
    }
    // A reader asked by hand, which no hook waits on: the hourly list's budget, never the spawn door's. This read starts
    // cold, and the door's budget does not walk a long agy conversation (900 children) once.
    let budget = HOURLY_COUNT_BUDGET_S;
    let census = std::sync::Mutex::new(Census::default());
    let list = |session: &str, path: &str| {
        with_count_budget(budget, || {
            with_census(global, &census, true, None, |guard, now, k| {
                guard.helpers(&json!({"session_id": session, "transcript_path": path}), now, k)
            })
        })
    };
    let word = |k: &str| record.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());
    if fleetd_seats::duty::claude_harness(record) {
        let session = word("session").ok_or("its record names no session")?;
        let home = word("config_home").ok_or("its record names no config home")?;
        let transcript = fleetd_infra::transcript::newest_transcript(home, session)
            .ok_or_else(|| format!("no session transcript under {}/projects", home.trim_end_matches('/')))?;
        return list(session, &transcript.to_string_lossy());
    }
    match fleetd_seats::recipe::program_row(record).map(|f| f.name).ok_or("its record names no program")? {
        "agy" => {
            let roots = agy_root_transcripts(proc_root, pids)?;
            if roots.is_empty() {
                return Err("none of its processes holds an agy conversation".into());
            }
            let mut out = Vec::new();
            for root in &roots {
                out.extend(list(&agy_conversation_id(root).unwrap_or_default(), root)?);
            }
            out.sort_by_key(helper_group);
            Ok(out)
        }
        "pi" => Ok(pi_helpers(proc_root, pids)?.into_iter()
            .map(|(pid, kind)| json!({"id": pid.to_string(), "label": kind, "act": null, "age_s": null, "state": "working"})).collect()),
        "devin" => {
            if pids.is_empty() {
                return Err("no process id names its live process".into());
            }
            let store = fleetd_seats::devinstore::store_of(record).ok_or("its record names no Devin data home")?;
            let since = record.get("started_at").and_then(Value::as_f64);
            let sessions = fleetd_seats::devinstore::held_sessions(&store, proc_root, pids)?;
            let mut out = Vec::new();
            for session in sessions {
                let ids = crate::devin::running_ids(&store, &session, since)?;
                // A title is a name only: one that did not read leaves the helper listed without it.
                let briefs = crate::devin::briefs_of(&store, &session, since, None).map(|b| b.briefs).unwrap_or_default();
                out.extend(ids.into_iter().map(|id| {
                    fleetd_seats::helperdoor::devin_line(&session, &id, briefs.iter().find(|b| b.agent == id))
                }));
            }
            out.sort_by_key(helper_group);
            Ok(out)
        }
        other => Err(format!("family {other} has no helper census")),
    }
}

/// Bind the count of a Devin session's running subagents ([`crate::devin::running_of`]) to duty 2's relaunch door.
pub fn devin_reader() -> fleetd_seats::atrest::DevinSubagents {
    std::sync::Arc::new(crate::devin::running_of)
}

pub(super) fn offer_budget() -> Option<(Instant, f64)> {
    if OWN_BUDGET_S.get().is_some() { return None; }
    fleetd_tasks::lane_census::bound_count_budget().filter(|&(_, seconds)| seconds <= HOURLY_COUNT_BUDGET_S)
}

pub(super) fn with_census<T>(
    global: &Path,
    census: &Mutex<Census>,
    fresh_proc: bool,
    offer: Option<(Instant, f64)>,
    f: impl FnOnce(&mut Census, f64, &Knobs) -> Result<T, String>,
) -> Result<T, String> {
    let mut knobs = Knobs::of(&Settings::load(global).map_err(|why| format!("settings unread ({why})"))?).reserve_off();
    let now = fleetd_infra::time::UtcTimestamp::now().ok_or("the clock did not read")?.as_unix_f64();
    let mut guard = if let Some((start, seconds)) = offer {
        // An hourly pass may still own the shared cursor. Its mutex wait is part of the offer.
        knobs.count_budget_s = seconds;
        let end = budget_deadline(start, seconds);
        loop {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() { return Err(unread_words("budget".into(), start, None, &knobs)); }
            match census.try_lock() {
                Ok(guard) => break guard,
                Err(std::sync::TryLockError::Poisoned(_)) => return Err("the helper census is poisoned".into()),
                Err(std::sync::TryLockError::WouldBlock) => std::thread::sleep(left.min(std::time::Duration::from_millis(5))),
            }
        }
    } else {
        census.lock().map_err(|_| "the helper census is poisoned")?
    };
    if fresh_proc {
        guard.look_again().map_err(|why| format!("the process table did not list ({why})"))?;
    }
    f(&mut guard, now, &knobs)
}

/// Read one Claude session's `subagents/` folder through `census` (shared incremental cursors), returning each
/// subagent's `(id, path, verdict)`. `Err` when the folder or `/proc` did not read.
///
/// The restart door (`age_cap` false) ends a harness on the answer, so it looks at the process table anew. The
/// carried read only lists and counts, so it answers from the window's pass ([`Census::held_shells`]): a walk for
/// each session folder was some 32 walks in one count of what is left.
pub(super) fn claude_rows_with(
    global: &Path,
    census: &std::sync::Arc<std::sync::Mutex<Census>>,
    dir: &Path,
    age_cap: bool,
) -> Result<Vec<(String, PathBuf, HelperVerdict)>, String> {
    let sess = dir.parent().ok_or_else(|| format!("{} has no session folder", dir.display()))?;
    match fs::symlink_metadata(dir) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(format!("{} ({e})", dir.display())),
        Ok(m) if !m.file_type().is_dir() => return Err(format!("{} is not a directory", dir.display())),
        Ok(_) => {}
    }
    let offer = if age_cap { offer_budget() } else { None };
    with_census(global, census, !age_cap, offer, |guard, now, knobs| {
        guard.helper_door_rows_mode(sess, now, knobs, age_cap)
    })
}

/// Unique normalized top-level agy transcripts held by `pids` via `<proc_root>/<pid>/fd/*` presence locks, deduplicated
/// through [`agy_parent_transcript`] so a parent and child lock in one tree never double-count. Fails closed (`Err`) on
/// missing pids, unreadable fds, missing presence locks, or missing/non-file transcripts.
pub(super) fn agy_root_transcripts(proc_root: &Path, pids: &[i32]) -> Result<BTreeSet<String>, String> {
    if pids.is_empty() {
        return Err("no process id names its live process".into());
    }
    let mut roots = BTreeSet::new();
    for &pid in pids {
        for (id, homes) in fleetd_seats::wake::relaunch::agy_presence(proc_root, pid)? {
            for home in homes {
                let path = agy_transcript(&home.join("brain"), &id);
                let meta = fs::metadata(&path)
                    .map_err(|err| format!("its subagent transcript did not read ({err})"))?;
                if !meta.is_file() {
                    return Err("its subagent transcript is not a file".into());
                }
                let raw = path.to_string_lossy().into_owned();
                let root = normpath(&agy_parent_transcript(&raw, None).unwrap_or(raw));
                roots.insert(root);
            }
        }
    }
    if roots.is_empty() {
        return Err("no process of it holds a presence lock that names its conversation".into());
    }
    Ok(roots)
}

/// The running helpers of the Devin session `payload` names, by the CLI's own store, in [`Census::live`]'s words. None: the
/// seat runs another program, or the call names no session.
pub(crate) fn devin_live(record: Option<&Value>, payload: &Value) -> Option<Value> {
    let record = record?.as_object().filter(|r| fleetd_seats::recipe::program_row(r).is_some_and(|p| p.name == "devin"))?;
    let session = payload["session_id"].as_str().filter(|s| !s.is_empty())?;
    let count = fleetd_seats::devinstore::store_of(record).ok_or_else(|| "its record names no Devin data home".to_owned())
        .and_then(|store| crate::devin::running_of(&store, session, record.get("started_at").and_then(Value::as_f64)));
    Some(match count {
        Ok(live) => json!({"live": live, "why": {}, "parts": {}}),
        Err(why) => json!({"live": null, "why": {"reader": "devin-store", "what": "the Devin session store", "how": why}, "parts": {}}),
    })
}

/// The variable the pi harness sets on a helper it starts, to its agent type (its `harness/pi-local/seat.ts.in`). The
/// helper drops it at once, so nothing the helper runs carries it.
pub(super) const PI_HELPER: &[u8] = b"PI_LOCAL_HELPER=";

/// The running helpers of a pi seat, `(pid, agent type)`: each is a process of its own below the seat's (`roots`), and its
/// transcript lies beside the seat's, not in a `subagents/` folder, so the walk over transcripts counted none of them.
/// Err when no process of the seat reads.
pub(crate) fn pi_helpers(proc_root: &Path, roots: &[i32]) -> Result<Vec<(i32, String)>, String> {
    if !roots.iter().any(|pid| proc_root.join(pid.to_string()).is_dir()) {
        return Err("no live process of it is found".into());
    }
    let (mut out, mut seen, mut todo) = (Vec::new(), BTreeSet::new(), roots.to_vec());
    while let Some(pid) = todo.pop() {
        if !seen.insert(pid) {
            continue;
        }
        // fail-open-allow: a process that ended meanwhile, or another user's, is no helper of this seat
        let environ = fs::read(proc_root.join(pid.to_string()).join("environ")).unwrap_or_default();
        if let Some(kind) = environ.split(|b| *b == 0).find_map(|var| var.strip_prefix(PI_HELPER)) {
            out.push((pid, String::from_utf8_lossy(kind).into_owned()));
            continue;
        }
        let Ok(parent) = u32::try_from(pid) else { continue };
        todo.extend(fleetd_infra::proc::direct_children(proc_root, parent).into_iter().filter_map(|kid| i32::try_from(kid).ok()));
    }
    out.sort_unstable();
    Ok(out)
}

/// How many helpers run in the pi seat `record` names, by its recorded process. None: the seat runs another program.
pub(crate) fn pi_count(record: Option<&Value>, proc_root: &Path) -> Option<Result<i64, String>> {
    let record = record?.as_object().filter(|r| fleetd_seats::recipe::program_row(r).is_some_and(|p| p.name == "pi"))?;
    let root = fleetd_seats::working::live_pid(proc_root, record).and_then(|pid| i32::try_from(pid).ok());
    Some(root.ok_or_else(|| "its record names no live process".to_owned())
        .and_then(|pid| pi_helpers(proc_root, &[pid])).map(|found| i64::try_from(found.len()).unwrap_or(i64::MAX)))
}

/// [`pi_count`] in [`Census::live`]'s words.
pub(crate) fn pi_live(record: Option<&Value>, proc_root: &Path) -> Option<Value> {
    Some(match pi_count(record, proc_root)? {
        Ok(live) => json!({"live": live, "why": {}, "parts": {}}),
        Err(why) => json!({"live": null, "why": {"reader": "pi-processes", "what": "the pi seat's processes", "how": why}, "parts": {}}),
    })
}

/// `{session: count}` of every Devin session held by `pids` that has running subagents (`crate::devin::running_of`).
pub(super) fn devin_sessions_of(record: &Map<String, Value>, pids: &[i32], proc_root: &Path) -> Result<BTreeMap<String, u64>, String> {
    if pids.is_empty() {
        return Err("no process id names its live process".into());
    }
    let store = fleetd_seats::devinstore::store_of(record).ok_or("its record names no Devin data home")?;
    let since = record.get("started_at").and_then(Value::as_f64);
    let mut running = BTreeMap::new();
    for session in fleetd_seats::devinstore::held_sessions(&store, proc_root, pids)? {
        let count = crate::devin::running_of(&store, &session, since)?;
        if count > 0 {
            running.insert(session, count);
        }
    }
    Ok(running)
}

/// Bind this census's Claude subagent row verdict reader for [`fleetd_seats::helperdoor::living_with`].
pub fn helper_door_reader(global: &Path) -> fleetd_seats::atrest::ClaudeHelperRows {
    let (global, census) = (global.to_path_buf(), Arc::new(Mutex::new(Census::default().with_shared_walks())));
    Arc::new(move |dir: &Path| claude_rows_with(&global, &census, dir, false))
}

/// THE ONE helper-counting census reader for `helperdoor::living`, `relaunch.rs`, `seatmem::devin_helpers` and
/// `precompute::helpers_of`: shares one incremental `Census` across Claude, agy and Devin so restart door, relaunch,
/// precompute, board, stopguard-slots and lane-capacity agree on ONE count and fail closed on unknown.
pub fn helper_census(global: &Path) -> fleetd_seats::atrest::HelperCensus {
    helper_census_with_carried(global).0
}

pub fn helper_census_with_carried(
    global: &Path,
) -> (fleetd_seats::atrest::HelperCensus, fleetd_seats::atrest::ClaudeHelperRows) {
    let shared_census = Arc::new(Mutex::new(Census::default().with_shared_walks()));
    let claude_rows: fleetd_seats::atrest::ClaudeHelperRows = {
        let (global, census) = (global.to_path_buf(), Arc::clone(&shared_census));
        Arc::new(move |dir: &Path| claude_rows_with(&global, &census, dir, false))
    };
    let carried_rows: fleetd_seats::atrest::ClaudeHelperRows = {
        let (global, census) = (global.to_path_buf(), Arc::clone(&shared_census));
        Arc::new(move |dir: &Path| {
            let read = || claude_rows_with(&global, &census, dir, true);
            if OWN_BUDGET_S.get().is_some() || offer_budget().is_some() {
                read()
            } else {
                with_count_budget(HOURLY_COUNT_BUDGET_S, read)
            }
        })
    };
    let devin_sessions: fleetd_seats::atrest::DevinSessions = Arc::new(devin_sessions_of);
    let seat_helpers: fleetd_seats::atrest::SeatHelpers = {
        let (global, census, claude_rows, devin_sessions) = (
            global.to_path_buf(),
            Arc::clone(&shared_census),
            Arc::clone(&claude_rows),
            Arc::clone(&devin_sessions),
        );
        Arc::new(move |record: &Map<String, Value>, pids: &[i32], proc_root: &Path| -> Result<usize, String> {
            if fleetd_seats::census::remote_node(&Value::Object(record.clone())).is_some() {
                return Err("seat runs on a remote node".into());
            }
            if fleetd_seats::duty::claude_harness(record) {
                let session = record
                    .get("session")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or("its record names no session")?;
                let now = fleetd_infra::time::UtcTimestamp::now()
                    .ok_or("the clock did not read")?
                    .as_unix_f64();
                let since = record.get("started_at").and_then(Value::as_f64).unwrap_or(now - 86_400.0);
                let dirs = fleetd_seats::helperdoor::folders(record, session, since)
                    .ok_or("no transcript of its session is found")?;
                let reading = fleetd_seats::helperdoor::living_summary(&dirs, since, Some(&claude_rows));
                if let Some(why) = reading.unknown() {
                    return Err(why);
                }
                return Ok(reading.helpers.len());
            }
            let family = fleetd_seats::recipe::program_row(record)
                .map(|f| f.name)
                .ok_or("its record names no program")?;
            match family {
                "agy" => {
                    let roots = agy_root_transcripts(proc_root, pids)?;
                    // AGY helper counts do not read Claude's `/proc` task-output holders; avoid an unnecessary `/proc` walk.
                    with_census(&global, &census, false, None, |guard, now, knobs| {
                        let mut total: usize = 0;
                        for root in &roots {
                            let sid = agy_conversation_id(root).unwrap_or_default();
                            let payload = json!({"session_id": sid, "transcript_path": root});
                            let got = guard.live(&payload, None, now, knobs);
                            let n = got["live"].as_u64().ok_or_else(|| {
                                got["why"]["how"].as_str().unwrap_or("the agy census did not read").to_owned()
                            })?;
                            total = total.saturating_add(usize::try_from(n).unwrap_or(usize::MAX));
                        }
                        Ok(total)
                    })
                }
                "pi" => pi_helpers(proc_root, pids).map(|found| found.len()),
                "devin" => {
                    let running = devin_sessions(record, pids, proc_root)?;
                    let mut total: usize = 0;
                    for count in running.into_values() {
                        total = total.saturating_add(usize::try_from(count).unwrap_or(usize::MAX));
                    }
                    Ok(total)
                }
                other => Err(format!("family {other} has no helper census")),
            }
        })
    };
    (fleetd_seats::atrest::HelperCensus { claude_rows, seat_helpers, devin_sessions }, carried_rows)
}

pub fn background_censuses(global: &Path) -> fleetd_seats::foldswitch::Censuses {
    let census = std::sync::Arc::new(std::sync::Mutex::new(Census::default()));
    let knobs = {
        let global = global.to_path_buf();
        std::sync::Arc::new(move || Settings::load(&global).ok().map(|s| Knobs::of(&s)))
    };
    let (alive_census, alive_knobs) = (census.clone(), knobs.clone());
    fleetd_seats::foldswitch::Censuses {
        alive: std::sync::Arc::new(move |transcript, agent| {
            let k = alive_knobs()?;
            alive_census.lock().ok()?.helper_alive(transcript, agent, &k)
        }),
        settle: std::sync::Arc::new(move |transcript, sessions| {
            let k = knobs()?;
            let mut census = census.lock().ok()?;
            // A process table that does not list is UNKNOWN, which settles nothing.
            census.look_again().ok()?;
            census.prefix_census(transcript, sessions, &k, Path::new("/proc"))
        }),
        started: std::sync::Arc::new(|transcript| {
            let sess = transcript.with_extension("");
            harness_started(&sess, Path::new("/proc"))
        }),
    }
}
