
use crate::{machinewait, settings::Settings};
use fleetd_seats::{
    atrest::HelperVerdict,
    helperdoor::{
        background_starts, is_shell_id, lookup_parent_stop, open_bg_shells_cached, paused_for_own_work_at, read_at, task_ids, BgStartLookup, BgStartStore,
        OpenBgLookup, Runs, StopLookup, StopSettings, StopSince,
    },
};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use fleetd_infra::filecache::FileStamp;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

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
    let budget = Settings::load(global).map_err(|why| format!("settings unread ({why})"))?.number("runnext.count_budget_s").unwrap_or_default();
    let census = std::sync::Mutex::new(Census::default());
    let list = |session: &str, path: &str| {
        with_count_budget(budget, || {
            with_census(global, &census, true, |guard, now, k| {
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
            let store = fleetd_seats::devinstore::store_of(record).ok_or("its record names no Devin data home")?;
            let since = record.get("started_at").and_then(Value::as_f64);
            let sessions = fleetd_seats::devinstore::held_sessions(&store, proc_root, pids)?;
            if sessions.is_empty() {
                return Err("none of its processes holds a Devin session".into());
            }
            let mut out = Vec::new();
            for session in sessions {
                let ids = crate::devin::running_ids(&store, &session, since)?;
                // A title is a name only: one that did not read leaves the helper listed without it.
                let briefs = crate::devin::briefs_of(&store, &session, since, None).map(|b| b.briefs).unwrap_or_default();
                out.extend(ids.into_iter().map(|id| {
                    let label: String = briefs.iter().find(|b| b.agent == id).map_or("", |b| b.title.trim()).chars().take(60).collect();
                    json!({"id": id, "label": label, "act": null, "age_s": null, "state": "working"})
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

fn with_census<T>(
    global: &Path,
    census: &Mutex<Census>,
    fresh_proc: bool,
    f: impl FnOnce(&mut Census, f64, &Knobs) -> Result<T, String>,
) -> Result<T, String> {
    let knobs = Knobs::of(&Settings::load(global).map_err(|why| format!("settings unread ({why})"))?).reserve_off();
    let now = fleetd_infra::time::UtcTimestamp::now().ok_or("the clock did not read")?.as_unix_f64();
    let mut guard = census.lock().map_err(|_| "the helper census is poisoned")?;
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
fn claude_rows_with(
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
    with_census(global, census, !age_cap, |guard, now, knobs| guard.helper_door_rows_mode(sess, now, knobs, age_cap))
}

/// Unique normalized top-level agy transcripts held by `pids` via `<proc_root>/<pid>/fd/*` presence locks, deduplicated
/// through [`agy_parent_transcript`] so a parent and child lock in one tree never double-count. Fails closed (`Err`) on
/// missing pids, unreadable fds, missing presence locks, or missing/non-file transcripts.
fn agy_root_transcripts(proc_root: &Path, pids: &[i32]) -> Result<BTreeSet<String>, String> {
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
const PI_HELPER: &[u8] = b"PI_LOCAL_HELPER=";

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
fn devin_sessions_of(record: &Map<String, Value>, pids: &[i32], proc_root: &Path) -> Result<BTreeMap<String, u64>, String> {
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
        Arc::new(move |dir: &Path| match hourly_count_budget(&global) {
            Some(budget) => with_count_budget(budget, || claude_rows_with(&global, &census, dir, true)),
            None => claude_rows_with(&global, &census, dir, true),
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
                    with_census(&global, &census, false, |guard, now, knobs| {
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

/// A session's live subagents: how many, how many of them only wait for a machine, those that have reported and still
/// count as open though nothing of their own runs, `{id, label}` each ([`REPORTED_MAX`] at most), and the background
/// tasks whose output file was not written for [`QUIET_TASK_S`] ([`Census::quiet_tasks`]).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveSplit {
    pub live: i64,
    pub waiting: i64,
    pub reported: Vec<Value>,
    pub quiet: Vec<Value>,
    /// The subagents that stand at a permission question nobody is shown, `{id, label, eval, cmd, since}` each ([`Asked`]).
    pub asked: Vec<Value>,
}

/// The reported subagents, and the quiet background tasks, one count names.
const REPORTED_MAX: usize = 8;
/// Parents walked from a pid to the shell that writes a task's output file: shell, its wrapper and a few pipeline
/// layers, so a loop or a deep build tree ends.
const OWNER_HOPS: usize = 8;
/// Leading argv words read as a command's start: an interpreter and its flag stand before the program.
const ARGV_STARTS: usize = 3;
/// Processes walked under one task's holders, so a build tree cannot make a census read all of /proc.
const TREE_MAX: usize = 64;
/// Characters of a task's command shown in a one-line note.
const CMD_SHOWN: usize = 60;
/// Tools the harness ends within ten minutes by itself, so one of their calls still open long after that was never started:
/// a shell call past its own longest timeout, a file or page tool. A nested helper, a `Poll` and a code-mode script that
/// waits for its own end can all stay open for hours and are not among them.
const BOUNDED_TOOLS: [&str; 7] = ["Bash", "Read", "Edit", "Write", "NotebookEdit", "WebFetch", "WebSearch"];
/// The harness's own words, in a `repl-status` event, for a script whose inner call stands at a permission prompt.
const PROMPT_WORDS: &str = "may be waiting for the user to answer a permission prompt";
const PROMPT_WORDS_TEST: &str = PROMPT_WORDS;

#[derive(Clone, Debug, Default)]
pub struct Knobs {
    pub live_max_age_s: f64,
    pub tail_bytes: u64,
    pub notify_window_bytes: u64,
    pub notify_scan_max: u64,
    pub stop_statuses: Vec<String>,
    pub interrupt_marker: String,
    pub waiting_marker: String,
    /// How long a child's transcript stands still before it counts as reported: the word of its shell's end may be on its
    /// way ([`REPORTED_QUIET_S`]).
    pub reported_quiet_s: f64,
    /// A background task whose output file was not written for this long is named to its seat ([`QUIET_TASK_S`], 0 off).
    pub quiet_task_s: f64,
    /// A running child with a call nobody answers ([`unanswered`]) is named to its seat once its transcript has stood still
    /// this long ([`UNASKED_CALL_S`], 0 off).
    pub unasked_call_s: f64,
    /// A running child whose call the harness says stands at a permission question ([`Asked`]) is told to its seat once the
    /// call has waited this long (`subagent_cap.asked_call_s`, 0 off).
    pub asked_call_s: f64,
    /// Least seconds the harness itself must say the call has not started (`started after ...`) before [`asked_in`] counts
    /// the repl-status hint as a permission question (`subagent_cap.asked_min_stood_s`, 0 off).
    pub asked_min_stood_s: f64,
    /// Seconds inside a call that waits for somebody else past which a child reads as waiting (`subagent_cap.machine_call_s`, 0
    /// off), and the commands that make such a call (`subagent_cap.machine_wait_commands`).
    pub machine_call_s: f64,
    pub machine_wait_commands: Vec<String>,
    pub count_budget_s: f64,
    pub shell_search_max: usize,
    /// Seconds one pass over the process table's task-output holders answers every count
    /// (`subagent_cap.shell_snapshot_s`): the pass reads every process's fd 1 and 2, and it was taken once a count, so
    /// a burst of turn ends walked /proc once each. 0 walks it at every count.
    pub shell_snapshot_s: f64,
    /// The shell memo's bound, the most rows the live-shell owner memo and the transcripts' start indexes each hold
    /// (`subagent_cap.shell_memo_max`).
    pub shell_memo_max: usize,
    /// The spawn door's lane reservations (`fleetd_infra::spawnreserve`, read by `live`): their record's folder, and the
    /// TTL past which a take stops holding a lane. Empty root: no reservations are counted (a caller that never made one).
    pub reserve_root: std::path::PathBuf,
    pub reserve_ttl_s: f64,
}

std::thread_local! {
    /// The budget a caller on this thread counts with ([`with_count_budget`]).
    static OWN_BUDGET_S: std::cell::Cell<Option<f64>> = const { std::cell::Cell::new(None) };
}

/// Run `f` with every helper count it takes on this thread given `seconds` in place of the spawn door's
/// `subagent_cap.count_budget_s`: for the hourly list and [`helpers_of`] (`runnext.count_budget_s`), which no hook waits on. The door's
/// own counts run on their own threads and keep its budget.
pub(crate) fn with_count_budget<T>(seconds: f64, f: impl FnOnce() -> T) -> T {
    struct Back(Option<f64>);
    impl Drop for Back {
        fn drop(&mut self) {
            OWN_BUDGET_S.set(self.0);
        }
    }
    let _back = Back(OWN_BUDGET_S.replace(Some(seconds)));
    f()
}

/// The budget a reader that is no spawn door counts with ([`with_count_budget`]): `runnext.count_budget_s`, the hourly
/// list's. None when the settings do not read or name no usable budget, so the caller keeps the door's own.
fn hourly_count_budget(global: &Path) -> Option<f64> {
    Settings::load(global)
        .ok()?
        .number("runnext.count_budget_s")
        .filter(|n| n.is_finite() && *n > 0.0)
}

const SHELL_SEARCH_MAX: usize = 400;
const NOTIFY_SCAN_MAX: u64 = 64;
const REPORTED_QUIET_S: f64 = 600.0;
const QUIET_TASK_S: f64 = 1800.0;
const UNASKED_CALL_S: f64 = 900.0;

impl Knobs {
    pub fn of(s: &Settings) -> Knobs {
        let n = |k: &str| s.number(k).unwrap_or_default();
        Knobs {
            live_max_age_s: n("subagent_cap.live_max_age_s"),
            tail_bytes: fleetd_seats::helperdoor::DEFAULT_TAIL_BYTES,
            notify_window_bytes: fleetd_seats::helperdoor::DEFAULT_NOTIFY_WINDOW_BYTES,
            notify_scan_max: NOTIFY_SCAN_MAX,
            stop_statuses: fleetd_seats::helperdoor::DEFAULT_STOP_STATUSES.iter().map(|w| (*w).to_owned()).collect(),
            interrupt_marker: s.text("subagent_cap.interrupt_marker"),
            waiting_marker: fleetd_seats::helperdoor::DEFAULT_WAITING_MARKER.to_owned(),
            reported_quiet_s: REPORTED_QUIET_S,
            quiet_task_s: QUIET_TASK_S,
            unasked_call_s: UNASKED_CALL_S,
            asked_call_s: 120.0,
            asked_min_stood_s: 30.0,
            machine_call_s: 90.0,
            machine_wait_commands: ["fab job wait", "fab test", "fleet land", "fleet chat wait", "sleep"]
                .into_iter()
                .map(str::to_owned)
                .collect(),
            count_budget_s: OWN_BUDGET_S.get().unwrap_or_else(|| n("subagent_cap.count_budget_s")).max(0.0),
            shell_search_max: SHELL_SEARCH_MAX,
            shell_snapshot_s: n("subagent_cap.shell_snapshot_s").max(0.0),
            shell_memo_max: n("subagent_cap.shell_memo_max").max(1.0) as usize,
            reserve_root: std::path::PathBuf::new(),
            reserve_ttl_s: n("subagent_cap.reservation_ttl_s").max(1.0),
        }
    }

    /// Count the spawn door's lane reservations in `live` too, from the hooks state root they are kept under
    /// (`fleetd_infra::spawnreserve::path` is `<state root>/.state/rulehost/spawn-reservations.json`). A door that
    /// counts with this also judges the cap on the takes themselves (fleetd-hooks `reserve_spawn_lane`), so the two
    /// instruments read one number.
    pub(crate) fn reserving(mut self, state_root: &std::path::Path) -> Knobs {
        self.reserve_root = state_root.to_path_buf();
        self
    }

    /// Keep the census of what is on disk alone: every reader but a spawn door, and the rollback of [`Self::reserving`]
    /// ([`rest_reader`] sets it, since a rest leaves a launch's take alone).
    pub fn reserve_off(mut self) -> Knobs {
        self.reserve_root = std::path::PathBuf::new();
        self
    }

    fn stop_settings(&self) -> StopSettings {
        StopSettings {
            stop_statuses: self.stop_statuses.clone(),
            waiting_marker: self.waiting_marker.clone(),
            interrupt_marker: self.interrupt_marker.clone(),
            notify_window_bytes: self.notify_window_bytes,
            tail_bytes: self.tail_bytes,
            count_budget_s: self.count_budget_s,
            live_max_age_s: self.live_max_age_s,
        }
    }
}

const NOTE: &str = "<task-notification>";
/// The harness writes a completion record within a second of its transcript's last record (measured worst 0.61 s).
const META_SLACK_S: f64 = 2.0;
/// A shell this young whose start no transcript shows yet is not proven anyone's.
const YOUNG_S: f64 = 60.0;
/// How far before a shell's start its starter's transcript may have been written last.
const OWNER_SLACK_S: f64 = 600.0;
/// How far back the session's own transcript is searched for a shell's start the first time.
const PARENT_WINDOW: u64 = 16 << 20;
const MEMO_MAX: usize = 4096;
/// Ended helpers one census remembers ([`Census::settled`], a path and a stamp each): above what one pass over
/// every seat's folders lists, or each pass evicts what the next one asks for.
const SETTLED_MAX: usize = 32_768;

/// Initial bytes probed at byte 0 to read a transcript's birth timestamp (`transcript_head_ts`).
const FIRST_TS_PROBE_BYTES: u64 = 16 << 10;

/// Earliest parseable RFC3339 timestamp among up to 16 complete records at the start of a transcript.
/// Returns `None` if no complete line in the head carries a valid RFC3339 `timestamp` (fail-open).
fn first_head_ts(bytes: &[u8], truncated: bool) -> Option<f64> {
    let slice = if truncated {
        let whole = bytes.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        &bytes[..whole]
    } else {
        bytes
    };
    let mut min_ts: Option<f64> = None;
    let mut found = 0usize;
    for line in slice.split(|&b| b == b'\n').take(64) {
        if line.is_empty() {
            continue;
        }
        let Ok(probe) = serde_json::from_slice::<TsProbe<'_>>(line) else {
            continue;
        };
        let Some(ts_str) = probe.timestamp.as_deref() else {
            continue;
        };
        if let Some(ep) = fleetd_infra::time::UtcTimestamp::parse_rfc3339(ts_str).map(|t| t.as_unix_f64()) {
            min_ts = Some(min_ts.map_or(ep, |cur| cur.min(ep)));
            found += 1;
            if found >= TS_SAMPLE_MAX {
                break;
            }
        }
    }
    min_ts
}

#[derive(serde::Deserialize)]
struct TsProbe<'a> {
    #[serde(borrow)]
    timestamp: Option<std::borrow::Cow<'a, str>>,
}

/// How many timestamped records the head and tail scans sample for their wall-clock estimate: enough to
/// smooth one stray record, few enough that the scan never walks a chunk's worth of lines. A sampling bound inside
/// the estimate, not an operator dial.
const TS_SAMPLE_MAX: usize = 16;

/// The one workspace stamp ([`FileStamp`]): dev, ino, len, mtime and ctime all carried.
fn file_stamp(st: &fs::Metadata) -> FileStamp {
    FileStamp::from_meta(st)
}

type HarnessEntry = (i64, f64, String);

const RESUME_INDEX_MIN_TTL_S: f64 = 60.0;
const RESUME_CMDLINE_PROBE_BYTES: usize = 4096;
const RESUME_CMDLINE_MAX_BYTES: u64 = 1 << 20;

#[derive(Clone)]
struct ResumeProc {
    pid: i64,
    started: f64,
    ticks: String,
    config_dir: PathBuf,
}

/// Shared `/proc` `--resume` index across all sessions in a [`Census`], keyed by `proc` root and cached
/// for `max(Knobs::shell_snapshot_s, 15s)` so empty misses never re-walk every PID every 2 s.
struct ResumeIndex {
    proc: PathBuf,
    at: Instant,
    by_sid: Option<HashMap<String, Vec<ResumeProc>>>,
}

/// Cached live-harness lookup for one `(session, proc)` pair, bounded by `MEMO_MAX`.
/// Within `Knobs::shell_snapshot_s`, repeated lookups answer without walking `/proc` or `sessions/`;
/// past that window, proven live PIDs are verified in O(live) via `/proc/<pid>/stat` field 19 (~150 B)
/// rather than re-walking every `/proc/*/cmdline` (which read ~2 MB per walk on the hub).
struct HarnessCache {
    at: Instant,
    live: Option<Vec<HarnessEntry>>,
}

/// Cached `tail_walk` verdict for an unchanged child transcript (`FileStamp`, `tail_bytes`, `interrupt_marker`,
/// `asked_min_stood_s`), bounded by `MEMO_MAX`, avoiding repeated 64 KiB tail reads and JSON decodes while a lane is running.
#[derive(Clone)]
struct TailMemo {
    stamp: FileStamp,
    tail_bytes: u64,
    interrupt_marker: String,
    asked_min_stood_s: u64,
    walk: Walk,
}

/// The census's incremental memos, held by the resident across calls.
#[derive(Default)]
pub struct Census {
    owners: HashMap<(PathBuf, String), PathBuf>,
    /// Each transcript's background shell starts (`shell_started`, bounded by `Knobs::shell_memo_max`).
    starts: BgStartStore,
    /// Per-transcript earliest head timestamp cache (`transcript_head_ts`), keyed by path + `FileStamp`.
    head_ts: HashMap<PathBuf, (FileStamp, Option<f64>)>,
    settled: HashMap<PathBuf, (FileStamp, bool)>,
    /// Unchanged running child transcripts' parsed `tail_walk` verdicts, keyed by path.
    tails: HashMap<PathBuf, TailMemo>,
    /// Per-(session, proc) live-harness lookup cache (`cached_harness_started`).
    harnesses: HashMap<(PathBuf, PathBuf), HarnessCache>,
    /// Shared `/proc` `--resume` scan cache across all sessions for `max(shell_snapshot_s, 15s)`.
    resume_index: Option<ResumeIndex>,
    /// How many full live-harness lookups (registry + optional `/proc` resume walk) this census took.
    pub harness_walks: u64,
    /// How many full `/proc` `--resume` directory scans this census ran to populate `resume_index`.
    pub resume_proc_walks: u64,
    /// The last pass over the process table's task-output holders and when it was taken (`Knobs::shell_snapshot_s`): the
    /// one every census of this process shares ([`shared_holders`]).
    procs: Option<(Instant, Arc<Holders>)>,
    /// How many times this census found its pass past the window and asked for a newer one (the bound its tooth reads).
    pub walks: u64,
    /// Unchanged agy child transcript (running, waiting) verdicts (`agy_is_running`), keyed by child path.
    agy_tails: HashMap<PathBuf, (FileStamp, u64, (bool, bool))>,
    /// Unchanged agy subagent kill descriptors (`agy_killed`), keyed by descriptor path.
    agy_killed: HashMap<PathBuf, (FileStamp, bool)>,
    /// Each Workflow run's journal: its stamp, the bytes read, and the helpers it says ended (`flow_ended`).
    flows: HashMap<PathBuf, (FileStamp, u64, HashSet<String>)>,
    shared_walks: bool,
}

/// A reader that did not read: its phase's words, or the walk's budget.
struct Unread(String);

fn keep<K: std::hash::Hash + Eq + Clone, V>(table: &mut HashMap<K, V>, key: K, value: V) {
    keep_within(table, MEMO_MAX, key, value);
}

/// Keep `key` in `table` at no more than `max` rows. More than one is dropped when a setting lowered the bound under the table.
fn keep_within<K: std::hash::Hash + Eq + Clone, V>(table: &mut HashMap<K, V>, max: usize, key: K, value: V) {
    while table.len() >= max && !table.contains_key(&key) {
        let Some(k) = table.keys().next().cloned() else { break };
        table.remove(&k);
    }
    table.insert(key, value);
}

fn mtime(st: &fs::Metadata) -> f64 {
    st.mtime() as f64 + st.mtime_nsec() as f64 / 1e9
}

fn budget_deadline(start: Instant, budget_s: f64) -> Instant {
    let secs = if budget_s.is_finite() { budget_s.clamp(0.0, 3600.0) } else { 0.0 };
    start
        .checked_add(fleetd_infra::time::safe_duration_secs(secs))
        .unwrap_or(start)
}

const SHARED_WALK_S: f64 = 2.0;
/// The most verdicts the shared walk remembers; past it the table empties (entries live seconds anyway).
const SHARED_WALK_MAX: usize = 8192;

/// What one transcript's [`Census::is_running_at`] answered, kept briefly for every census that asks the
/// same question: the verdict, the stamps of every file the verdict was read against ([`verdict_watch`]:
/// the transcript, its parent's, its `finished` record's and a workflow run's journal — a kept verdict
/// counts only while all still hold them, so a stop the harness wrote anywhere the walk reads misses the
/// memo and the next census walks again instead of serving the stale "running"), and what the walk left
/// in the asking census's `tails`/`settled` for the path, restored on a hit so `count`'s parts and
/// `helpers` read the same detail a cold call leaves.
#[derive(Clone)]
struct SharedWalk {
    at: Instant,
    sess: PathBuf,
    /// `stop` and every knob the verdict reads, hashed: a settings change never reuses a verdict.
    sig: u64,
    age_cap: bool,
    read: (bool, bool, Vec<Vec<String>>),
    watch: Vec<(PathBuf, Option<FileStamp>)>,
    tails: Option<TailMemo>,
    settled: Option<(FileStamp, bool)>,
}

impl SharedWalk {
    /// Leave in `census` what the walked call left for `path`: its tail memo and settled stamp, so
    /// `count`'s parts and `helpers` read the same detail a cold call would have left.
    fn restore(&self, census: &mut Census, path: &Path) {
        match &self.tails {
            Some(t) => {
                census.tails.insert(path.to_path_buf(), t.clone());
            }
            None => {
                census.tails.remove(path);
            }
        }
        match self.settled {
            Some(s) => {
                census.settled.insert(path.to_path_buf(), s);
            }
            None => {
                census.settled.remove(path);
            }
        }
    }
}

fn shared_walk_table() -> &'static Mutex<HashMap<PathBuf, SharedWalk>> {
    static TABLE: OnceLock<Mutex<HashMap<PathBuf, SharedWalk>>> = OnceLock::new();
    TABLE.get_or_init(|| {
        fleetd_infra::heap::register(|| {
            let r = fleetd_infra::heap::Reading::new(
                "planner.census.shared_walk",
                "census.rs:SHARED_WALK_TABLE",
                "task/23906: per-transcript running verdicts shared across this process's walk-enabled censuses for SHARED_WALK_S",
            )
            .bound(SHARED_WALK_MAX);
            Some(vec![r.read(shared_walk_table(), |r, c| r.entries(c.len()))])
        });
        Mutex::new(HashMap::new())
    })
}

/// The verdict-relevant `stop` and knobs hashed for [`SharedWalk::sig`]: every field `is_running_at`,
/// `tail_walk`, the parent's stop search and the pause hold can read. The spawn door's reservations, the
/// process-table snapshot windows and the count-level quiet/asked filters are not verdict content, and the
/// per-call deadline only decides whether a read finishes (an unread answer is never kept).
fn shared_sig(stop: &str, k: &Knobs) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    stop.hash(&mut h);
    k.live_max_age_s.to_bits().hash(&mut h);
    k.tail_bytes.hash(&mut h);
    k.notify_window_bytes.hash(&mut h);
    k.notify_scan_max.hash(&mut h);
    k.stop_statuses.hash(&mut h);
    k.interrupt_marker.hash(&mut h);
    k.waiting_marker.hash(&mut h);
    k.asked_min_stood_s.to_bits().hash(&mut h);
    k.machine_wait_commands.hash(&mut h);
    k.shell_memo_max.hash(&mut h);
    h.finish()
}

/// The session transcript `sess`'s stop envelopes live in — the walk's `notified_until` parent, the
/// pause hold's `parent_stopped_at_with` and the shared walk's parent stamp read the same file
/// ([`Census::is_running_at_walk`]).
fn parent_transcript(sess: &Path) -> PathBuf {
    sess.parent()
        .and_then(|dir| {
            sess.file_name()
                .and_then(|n| n.to_str())
                .and_then(|sid| fleetd_infra::transcript::in_folder(dir, sid).map(|(p, _)| p))
        })
        .unwrap_or_else(|| with_ext(sess, "jsonl"))
}

/// The files one transcript's running verdict is read against, for the shared walk's freshness stamps:
/// the transcript itself, the parent transcript its stop envelopes and pause note live in, the
/// `finished` record [`finished_record`] reads beside it, and — for a Workflow helper — the run's
/// `journal.jsonl` [`Census::flow_ended`] reads. An append or a new file anywhere in the list misses
/// the kept verdict; what no file holds (a `/proc` holder dying) stays bounded by [`SHARED_WALK_S`].
fn verdict_watch(sess: &Path, path: &Path) -> Vec<PathBuf> {
    let mut watch = vec![path.to_path_buf(), parent_transcript(sess), finished_meta_path(path)];
    if let Some(flow) = path.parent().filter(|d| d.parent().and_then(Path::file_name).is_some_and(|n| n == "workflows")) {
        watch.push(flow.join("journal.jsonl"));
    }
    watch
}

/// The shared verdict for `path` when it is fresh: `age_cap`/`sig`/`sess` all agreeing, inside
/// [`SHARED_WALK_S`], and every file of [`verdict_watch`] still holding the stamp the walk read — any
/// append to one of them (a helper's `finished` record or its stop in the parent) misses and the
/// caller walks again.
fn shared_walk_get(sess: &Path, path: &Path, age_cap: bool, sig: u64) -> Option<SharedWalk> {
    let hit = shared_walk_table()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(path)
        .filter(|e| e.sess == sess && e.age_cap == age_cap && e.sig == sig && e.at.elapsed().as_secs_f64() < SHARED_WALK_S)
        .cloned()?;
    hit.watch
        .iter()
        .all(|(p, s)| FileStamp::of_file(p) == *s)
        .then_some(hit)
}

/// Keep the verdict `census` just computed for `path`, with the `tails`/`settled` state it left behind
/// and the stamps of every file of [`verdict_watch`] the verdict was read against.
fn shared_walk_keep(sess: &Path, path: &Path, age_cap: bool, sig: u64, read: (bool, bool, Vec<Vec<String>>), census: &Census) {
    let mut table = shared_walk_table().lock().unwrap_or_else(|e| e.into_inner());
    if table.len() >= SHARED_WALK_MAX && !table.contains_key(path) {
        table.retain(|_, e| e.at.elapsed().as_secs_f64() < SHARED_WALK_S);
        if table.len() >= SHARED_WALK_MAX {
            table.clear();
        }
    }
    table.insert(
        path.to_path_buf(),
        SharedWalk {
            at: Instant::now(),
            sess: sess.to_path_buf(),
            sig,
            age_cap,
            read,
            watch: verdict_watch(sess, path)
                .into_iter()
                .map(|p| {
                    let stamp = FileStamp::of_file(&p);
                    (p, stamp)
                })
                .collect(),
            tails: census.tails.get(path).cloned(),
            settled: census.settled.get(path).copied(),
        },
    );
}

/// [`Census::is_running_at`] test seam: how many verdicts the shared walk actually computed (memo misses).
#[cfg(test)]
static SHARED_WALK_WALKS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

impl Census {
    pub fn with_shared_walks(mut self) -> Census {
        self.shared_walks = true;
        self
    }

    pub fn live(&mut self, payload: &Value, enough: Option<u64>, now: f64, k: &Knobs) -> Value {
        let mut why = Map::new();
        let mut parts = Map::new();
        let live = self.count(payload, enough, now, k, &mut why, &mut parts);
        let mut live = live;
        if !k.reserve_root.as_os_str().is_empty() {
            let payload_session = payload.get("session_id").and_then(Value::as_str);
            let payload_seat = payload.get("seat").and_then(Value::as_str);
            match reserve_takes(&k.reserve_root, k.reserve_ttl_s, now) {
                Ok(takes) => {
                    let held = takes
                        .iter()
                        .filter(|t| t.belongs_to(payload_session, payload_seat))
                        .count() as u64;
                    if let Some(waiting) = parts.get("waiting").and_then(Value::as_u64) {
                        parts.insert("waiting".into(), json!(waiting + held));
                    }
                    if held > 0 {
                        parts.insert("reserved".into(), json!(held));
                    }
                    live = live.map(|n| n + held);
                }
                // An unread reservation is an unread part, never zero: the count is UNKNOWN with its reason.
                Err(why_text) => {
                    set(&mut why, "spawn-reservation", "the spawn door's lane reservations", &why_text);
                    live = None;
                }
            }
        }
        json!({"live": live, "why": why, "parts": parts})
    }

    /// The live subagents of `payload`'s session and how many of them only wait: a turn ended over its own background work, or
    /// a call that waits for somebody else (`Knobs::machine_wait_commands`) open past `subagent_cap.machine_call_s`. A launch's
    /// reserved lane is live and waits for nothing. None: the count did not read.
    pub fn live_split(&mut self, payload: &Value, now: f64, k: &Knobs) -> Option<LiveSplit> {
        let got = self.live(payload, None, now, k);
        let part = |name: &str| got["parts"][name].as_i64().unwrap_or(0);
        got["live"].as_i64().map(|live| LiveSplit {
            live,
            waiting: part("waiting") - part("reserved"),
            reported: got["parts"]["reported"].as_array().cloned().unwrap_or_default(),
            quiet: got["parts"]["quiet"].as_array().cloned().unwrap_or_default(),
            asked: got["parts"]["asked"].as_array().cloned().unwrap_or_default(),
        })
    }

    pub fn lanes(&mut self, payload: &Value, now: f64, k: &Knobs) -> Value {
        let live = self.live(payload, None, now, k);
        if session_dir(payload).is_none() {
            return json!({"live": live, "why": "no session transcript for this seat"});
        }
        // A budget the row walk spent is a row half that did not read: the shells still read below, and the caller prints
        // the rows' half UNKNOWN naming it rather than a count without them.
        let mut rows_why = None;
        let mut rows: Vec<Value> = Vec::new();
        match self.walk(payload, now, k) {
            Ok(walked) => {
                for (stop, path, read) in walked {
                    rows.push(json!({"agent": stop, "path": path.to_string_lossy(), "running": read}));
                }
            }
            Err(why) => rows_why = Some(why),
        }
        // The shell half rides beside the rows WHATEVER it read: `Ok` carries `shells`, `Err` carries `shells_why`. The
        // rows this walk measured are kept in both cases — an unread shell half must never discard a real row count and
        // turn it into a confident `0 running` (THE LAW: a table that did read is printed, a table that did not is
        // UNKNOWN with its reason).
        let mut half = self.shells(payload, now, k).unwrap_or_else(|half| half);
        if let Some(why) = rows_why {
            half.insert("why".into(), json!(why));
        }
        // lane_ledger::holding counts ended owners, not shells. Join the ownership already
        // proved by the shell read by full path (workflow children can share a short id).
        let mut owned: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for shell in half.get("shells").and_then(Value::as_array).into_iter().flatten() {
            if let (Some(path), Some(id)) = (shell["owner"].as_str().filter(|p| !p.is_empty()), shell["id"].as_str()) {
                owned.entry(path).or_default().push(id);
            }
        }
        for row in &mut rows {
            if let Some(ids) = row["path"].as_str().and_then(|path| owned.get(path)) {
                row["shells"] = json!(ids);
            }
        }
        half.insert("live".into(), live);
        half.insert("rows".into(), Value::Array(rows));
        Value::Object(half)
    }

    /// Each subagent transcript's running verdict by the id its parent's stop envelopes name (`<flow>/` before a Workflow
    /// child's): Some(running), or None when its tail did not read (UNKNOWN, never false). Err names a walk that did not
    /// read. This is the lane ledger's row half without its shells, for a reader that runs on every change (duty 8's
    /// lane-end tick): the parent's stop search reads on from this census's cursor and a settled transcript is not read
    /// again, so a run reads what was appended since the last, never the parent's window once per child.
    pub fn running(&mut self, payload: &Value, now: f64, k: &Knobs) -> Result<BTreeMap<String, Option<bool>>, String> {
        Ok(self.walk(payload, now, k)?.into_iter().map(|(stop, _, read)| (stop, read)).collect())
    }

    /// Subagent transcript rows `(agent, path, running)` without the live count or shell-owner `/proc` scan.
    /// Same row half as [`Census::lanes`] and [`Census::running`], for callers (`LiveChildCensus`) that
    /// only inspect subagent rows and discard `live` and `shells`.
    #[allow(clippy::type_complexity)]
    pub fn running_rows(
        &mut self,
        payload: &Value,
        now: f64,
        k: &Knobs,
    ) -> Result<Vec<(String, PathBuf, Option<bool>)>, String> {
        self.walk(payload, now, k)
    }

    /// Claude session subagent verdicts for the restart door ([`helper_census`]): walks ordinary and Workflow
    /// transcripts via `transcripts` + `is_running`, and calls any finished child still holding a live background shell
    /// (`holders`) `Runs::Shell`, so the restart door and [`Census::live`] count the same helpers. One untouched for
    /// `live_max_age_s`, which that count leaves out, is judged by the same reading and named `Runs::Silent`: the door ends
    /// its process, so it may not pass it over.
    #[cfg(test)]
    fn helper_door_rows(
        &mut self,
        sess: &Path,
        now: f64,
        k: &Knobs,
    ) -> Result<Vec<(String, PathBuf, HelperVerdict)>, String> {
        self.helper_door_rows_mode(sess, now, k, false)
    }

    /// Like [`helper_door_rows`]; when `age_cap` is true (hourly list `planlead::carried` and `lane-fill-nudge`),
    /// transcripts untouched for `subagent_cap.live_max_age_s` settle as `HelperVerdict::Ended` without opening `.meta.json`
    /// or `.jsonl`, while `holders_mode` still upgrades any old helper holding a live `/proc` shell to `Runs::Shell`.
    fn helper_door_rows_mode(
        &mut self,
        sess: &Path,
        now: f64,
        k: &Knobs,
        age_cap: bool,
    ) -> Result<Vec<(String, PathBuf, HelperVerdict)>, String> {
        let start = Instant::now();
        let deadline = budget_deadline(start, k.count_budget_s);
        let walked = transcripts(sess, now, Some(deadline), &Knobs { live_max_age_s: f64::INFINITY, ..k.clone() })
            .map_err(|Unread(what)| unread_words(what, start, None, k))?;
        let mut seen = BTreeSet::new();
        let mut rows = Vec::with_capacity(walked.len());
        for (stop, path, st) in walked {
            let silent = now - mtime(&st) >= k.live_max_age_s;
            let stamp = file_stamp(&st);
            if age_cap && silent {
                rows.push((stop, path, HelperVerdict::Ended));
                continue;
            }
            // Most old ones say so by their settled stamp, harness start time, meta, or workflow journal: no tail read.
            let settled_hit = self.settled.get(&path).is_some_and(|(kept, _)| *kept == stamp)
                || lookup_settled_walk(&path, stamp, k.tail_bytes, &k.interrupt_marker).is_some();
            let over = settled_hit
                || (silent && self.before_harness_cached(sess, &path, Some(&st), k) == Some(true))
                || (silent && {
                    let done = finished_record(&path, Some(&st)) || self.flow_ended(&path, Some(&st));
                    if done {
                        keep_within(&mut self.settled, SETTLED_MAX, path.clone(), (stamp, false));
                    }
                    done
                });
            if silent && !over && Instant::now() >= deadline {
                return Err(unread_words("budget".into(), start, Some(rows.len() as u64), k));
            }
            let read = if over {
                Some(false)
            } else {
                self.is_running_at(sess, &stop, &path, Some(&st), Some(now), age_cap, true, true, k, Some(deadline))
                    .map(|r| r.0)
            };
            let verdict = match read {
                Some(true) => HelperVerdict::Runs(if silent { Runs::Silent } else { Runs::Working }),
                Some(false) => HelperVerdict::Ended,
                None => HelperVerdict::Unread,
            };
            if read == Some(true) {
                seen.insert(path.clone());
            }
            rows.push((stop, path, verdict));
        }
        let mut why = Map::new();
        let held = match self.holders_mode(sess, now, &seen, Some(deadline), k, age_cap, &mut why) {
            Ok(Some(held)) => held,
            Ok(None) => {
                return Err(why
                    .get("how")
                    .and_then(Value::as_str)
                    .unwrap_or("the live-shell owner search did not read")
                    .to_owned());
            }
            Err(Unread(what)) => return Err(unread_words(what, start, None, k)),
        };
        for owner_path in held.into_keys() {
            if let Some(existing) = rows.iter_mut().find(|(_, p, _)| *p == owner_path) {
                existing.2 = HelperVerdict::Runs(Runs::Shell);
            } else {
                let id = owner_path
                    .file_stem()
                    .map(|n| n.to_string_lossy().trim_start_matches("agent-").to_owned())
                    .unwrap_or_default();
                if !id.is_empty() {
                    rows.push((id, owner_path, HelperVerdict::Runs(Runs::Shell)));
                }
            }
        }
        Ok(rows)
    }

    /// The session's live subagent transcripts, each with its running verdict, or the walk's UNKNOWN in words.
    fn walk(&mut self, payload: &Value, now: f64, k: &Knobs) -> Result<Vec<(String, PathBuf, Option<bool>)>, String> {
        if session_dir(payload).is_none() {
            return Err("no session transcript for this seat".into());
        }
        let start = Instant::now();
        let deadline = budget_deadline(start, k.count_budget_s);
        let unread = |(_, what, how): (&str, &str, String)| format!("{what} did not read ({how})");
        let sess = match layout(payload).map_err(unread)? {
            Layout::Agy(tpath) => {
                let walked = self.agy_walk(&tpath, None, now, k, deadline).map_err(unread)?;
                return Ok(walked.into_iter().map(|(cid, path, read)| (cid, path, read.map(|r| r.0))).collect());
            }
            Layout::Claude(sess) => sess,
        };
        let sess = sess.as_path();
        let walked = transcripts(sess, now, Some(deadline), k).map_err(|Unread(what)| unread_words(what, start, None, k))?;
        let walked = walked
            .into_iter()
            .map(|(stop, path, st)| {
                let read = self.is_running_at(sess, &stop, &path, Some(&st), Some(now), true, true, true, k, Some(deadline)).map(|r| r.0);
                (stop, path, read)
            })
            .collect::<Vec<_>>();
        Ok(walked)
    }

    /// One line per RUNNING helper of `payload`'s session, from the same walk [`Census::walk`] takes: `{id, label, act,
    /// age_s, state}`. `act` is the helper's last act in its own words (its last written sentence, else its last call's
    /// description - never the raw command); `age_s` the seconds since its newest stamp; `state` what it waits for. Err
    /// names a walk that did not read, never an empty list. Does not touch the spawn door's count, clock or budget.
    pub fn helpers(&mut self, payload: &Value, now: f64, k: &Knobs) -> Result<Vec<Value>, String> {
        if let Ok(Layout::Agy(tpath)) = layout(payload) {
            return self.agy_helpers(&tpath, now, k);
        }
        let mut out = Vec::new();
        for (stop, path, read) in self.walk(payload, now, k)? {
            // As the count: a child that did not read is UNKNOWN, never left out.
            if !read.ok_or_else(|| format!("{stop}'s transcript did not read"))? {
                continue;
            }
            let id = stop.rsplit('/').next().unwrap_or(&stop).to_owned();
            let walk = self.tails.get(&path).map(|m| &m.walk);
            let state = match walk {
                Some(w) if w.asked.is_some() => "stands at a permission question",
                Some(w) if !w.shells.is_empty() => "waits for its background shell",
                Some(w) if w.waiting => "waits for a job",
                Some(_) => "working",
                None => "running",
            };
            let age_s = walk.and_then(|w| w.newest.as_deref())
                .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339)
                .map(|t| (now - t.as_unix_f64()).max(0.0));
            out.push(json!({"id": id, "label": label_of(&path), "act": walk.and_then(|w| w.last_act.clone()),
                            "age_s": age_s, "state": state}));
        }
        out.sort_by_key(helper_group);
        Ok(out)
    }

    /// [`Census::helpers`] of an agy conversation, over [`Census::agy_walk`] as the count: the name is the role its
    /// parent's subagent descriptor gives it, the act its last written sentence, else its last call's `toolSummary`.
    fn agy_helpers(&mut self, tpath: &str, now: f64, k: &Knobs) -> Result<Vec<Value>, String> {
        let rows = self
            .agy_walk(tpath, None, now, k, budget_deadline(Instant::now(), k.count_budget_s))
            .map_err(|(_, what, how)| format!("{what} did not read ({how})"))?;
        let root = agy_parent_transcript(tpath, None).unwrap_or_else(|| tpath.to_owned());
        let parents: Vec<PathBuf> =
            std::iter::once(up(&root, 3)).chain(rows.iter().map(|(_, path, _)| up(&path.to_string_lossy(), 3))).collect();
        let mut out = Vec::new();
        for (cid, path, verdict) in rows {
            let (running, waiting) = verdict.ok_or_else(|| format!("{cid}'s transcript did not read"))?;
            if !running {
                continue;
            }
            let doc = parents.iter().find_map(|p| {
                let doc = read_head(&p.join(".system_generated/subagents").join(format!("{cid}.json")), 16384)?;
                serde_json::from_slice::<Value>(&doc).ok()
            });
            let label = doc.as_ref().and_then(|doc| {
                let d = &doc["subagentDescriptor"];
                d["role"].as_str().or_else(|| d["typeName"].as_str()).map(|s| s.trim().chars().take(60).collect::<String>())
            });
            let folder = doc.as_ref().and_then(|doc| doc["workspaceUris"][0].as_str()).map(|uri| uri.trim_start_matches("file://"));
            let records: Vec<Value> = tail(&path, k.tail_bytes)
                .ok_or_else(|| format!("{cid}'s transcript did not read"))?
                .iter()
                .filter_map(|l| serde_json::from_str(l).ok())
                .collect();
            let said = records.iter().rev().filter(|r| r["type"] == "PLANNER_RESPONSE").find_map(|r| {
                r["content"].as_str().map(shown).filter(|t| !t.is_empty())
            });
            let called = || {
                records.iter().rev().flat_map(|r| r["tool_calls"].as_array().into_iter().flatten().rev()).find_map(|c| {
                    let raw = c["args"]["toolSummary"].as_str()?;
                    // agy writes an argument as JSON text, or bare.
                    let word = serde_json::from_str::<String>(raw).unwrap_or_else(|_| raw.to_owned());
                    Some(shown(&word)).filter(|t| !t.is_empty())
                })
            };
            let age_s = records.iter().rev().find_map(|r| r["created_at"].as_str())
                .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339)
                .map(|t| (now - t.as_unix_f64()).max(0.0));
            let state = if waiting { "waits for its background task" } else { "working" };
            out.push(json!({"id": cid, "label": label.unwrap_or_default(), "act": said.or_else(called), "age_s": age_s, "state": state, "brief": path, "folder": folder}));
        }
        // The same order as [`Census::helpers`]: an agy helper stands at no permission question, so group 0 stays
        // empty and the ten-minute group is what the sort moves.
        out.sort_by_key(helper_group);
        Ok(out)
    }

    /// The shell half of the lane ledger (`_shells_for`'s inputs): every live background shell of the session with the owner
    /// the ONE owner search proved, the census's own harness rule applied, each shell's pids sorted. `shells` is
    /// `{id, pids, started, owner, unproven}` (`owner` null when no search proved one; an empty owner path is the session's
    /// own; `unproven` says the search could not read that id). `shells_why` names what did not read — the process table or
    /// the owner search — so a caller prints `shells UNKNOWN (<why>)` and never a confident zero. Err carries the same
    /// UNKNOWN document, so the caller that also read rows can still print them.
    pub fn shells(&mut self, payload: &Value, now: f64, k: &Knobs) -> Result<Map<String, Value>, Map<String, Value>> {
        let mut out = Map::new();
        let Some(sess) = session_dir(payload) else {
            return Err(unread_half("no session transcript for this seat".to_owned()));
        };
        let start = Instant::now();
        let deadline = budget_deadline(start, k.count_budget_s);
        let sid = sess.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let live = match self.held_shells(&sid, k) {
            Ok(live) => live,
            Err(e) => return Err(unread_half(format!("the process table did not read ({e})"))),
        };
        let live = match self.cached_harness_started(&sess, Path::new("/proc"), k) {
            Some(started) => live.into_iter().filter(|(_, s)| s.started.is_none_or(|at| at >= started)).collect(),
            None => live,
        };
        let (owners, unproven) = match self.shell_owners(&sess, &live, now, Some(deadline), k) {
            Ok(got) => got,
            Err(Unread(what)) => return Err(unread_half(unread_words(what, start, None, k))),
        };
        let mut shells = Vec::new();
        for (id, got) in live {
            let mut pids = got.pids;
            pids.sort_unstable();
            shells.push(json!({"id": id, "pids": pids, "started": got.started,
                               "owner": owners.get(&id).cloned().flatten().map(|p| p.to_string_lossy().into_owned()),
                               "unproven": unproven.contains(&id)}));
        }
        out.insert("shells".into(), Value::Array(shells));
        Ok(out)
    }

    fn count(
        &mut self,
        payload: &Value,
        enough: Option<u64>,
        now: f64,
        k: &Knobs,
        why: &mut Map<String, Value>,
        parts: &mut Map<String, Value>,
    ) -> Option<u64> {
        let sess = match layout(payload) {
            Ok(Layout::Agy(tpath)) => return self.agy_count(&tpath, enough, now, k, why, parts),
            Ok(Layout::Claude(sess)) => sess,
            Err((reader, what, how)) => {
                set(why, reader, what, &how);
                return None;
            }
        };
        let start = Instant::now();
        let deadline = budget_deadline(start, k.count_budget_s);
        let (mut count, mut waiting, mut walked) = (0u64, 0u64, 0u64);
        let mut reported = Vec::new();
        let mut stuck = Vec::new();
        let mut asked = Vec::new();
        let mut seen = BTreeSet::new();
        let mut phase = "walk";
        let got: Result<Option<BTreeMap<PathBuf, Vec<String>>>, Unread> = (|| {
            for (stop, path, st) in transcripts(&sess, now, Some(deadline), k)? {
                walked += 1;
                let Some((running, wait, open)) = self.is_running_at(&sess, &stop, &path, Some(&st), Some(now), true, true, true, k, Some(deadline)) else {
                    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    set(why, "child-tail", "a child transcript's tail", &format!("{name} did not read"));
                    return Ok(None);
                };
                if running {
                    count += 1;
                    if wait && now - mtime(&st) >= k.reported_quiet_s {
                        let id = stop.rsplit('/').next().unwrap_or(&stop).to_owned();
                        reported.push((id, path.clone(), self.tails.get(&path).map(|m| m.walk.shells.clone())));
                    }
                    if k.asked_call_s > 0.0 && asked.len() < REPORTED_MAX {
                        if let Some((a, shells)) = self.tails.get(&path).and_then(|m| m.walk.asked.as_ref().map(|a| (a, &m.walk.shells))) {
                            let since = a.at.unwrap_or_else(|| mtime(&st)) - a.stood;
                            if now - since >= k.asked_call_s {
                                let id = stop.rsplit('/').next().unwrap_or(&stop);
                                asked.push((json!({"id": id, "label": label_of(&path), "eval": a.eval, "cmd": a.cmd, "since": since}), shells.clone()));
                            }
                        }
                    }
                    if !wait && k.unasked_call_s > 0.0 && now - mtime(&st) >= k.unasked_call_s {
                        if let Some((act, own)) = self.tails.get(&path).and_then(|m| Some((m.walk.unanswered.clone()?, m.walk.shells.clone()))) {
                            stuck.push((stop.rsplit('/').next().unwrap_or(&stop).to_owned(), path.clone(), mtime(&st), act, own));
                        }
                    }
                    seen.insert(path);
                    let in_machine = !open.is_empty() && k.machine_call_s > 0.0 && now - mtime(&st) >= k.machine_call_s
                        && open.iter().all(|call| machinewait::waits(call, &k.machine_wait_commands));
                    waiting += u64::from(wait || in_machine);
                    if enough.is_some_and(|e| count - waiting >= e) {
                        parts.insert("working".into(), json!(count - waiting));
                        parts.insert("waiting".into(), json!(waiting));
                        parts.insert("partial".into(), json!(true));
                        return Ok(Some(BTreeMap::new()));
                    }
                }
            }
            phase = "owners";
            self.holders(&sess, now, &seen, Some(deadline), k, why)
        })();
        let held = match got {
            Ok(h) => h,
            Err(Unread(what)) => {
                let (reader, name) = if phase == "walk" {
                    ("census-walk", "the census's subagent transcript walk")
                } else {
                    ("shell-owners", "the census's live-shell owner search")
                };
                let how = if what == "budget" {
                    unread_words(what, start, Some(walked), k)
                } else {
                    format!("{what} did not list")
                };
                set(why, reader, name, &how);
                None
            }
        };
        if !why.is_empty() {
            why.insert("ms".into(), json!(start.elapsed().as_millis() as u64));
        }
        if parts.get("partial").is_some() {
            return Some(count);
        }
        let held = held?;
        let held_n = held.len() as u64;
        // One whose own shell still runs waits for it, a job's end or a test's, and goes on by itself: it has not reported.
        let sid = sess.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let live = self.held_shells(&sid, k).ok()?;
        let mut quiet = self.quiet_tasks(&sess, &live, now, k);
        // One whose own background shell still runs has something to wake it, and is left alone.
        quiet.extend(stuck.into_iter()
            .filter(|(.., own)| !own.iter().any(|id| live.contains_key(id)))
            .take(REPORTED_MAX)
            .map(|(id, path, since, act, _)| json!({"id": id, "helper": id, "label": label_of(&path), "since": since, "act": act})));
        let asked = asked.into_iter()
            .filter(|(_, shells)| asked_told(shells, &live))
            .map(|(v, _)| v)
            .collect::<Vec<_>>();
        if !asked.is_empty() {
            parts.insert("asked".into(), Value::Array(asked));
        }
        if !quiet.is_empty() {
            parts.insert("quiet".into(), Value::Array(quiet));
        }
        let reported = reported.into_iter()
            .filter(|(_, _, shells)| shells.as_ref().is_some_and(|own| !own.iter().any(|id| live.contains_key(id))))
            .take(REPORTED_MAX).map(|(id, path, _)| json!({"id": id, "label": label_of(&path)})).collect();
        parts.insert("reported".into(), Value::Array(reported));
        parts.insert("working".into(), json!(count - waiting));
        parts.insert("waiting".into(), json!(waiting + held_n));
        Some(count + held_n)
    }

    /// The session's background tasks whose output file was not written for `k.quiet_task_s` and are nobody's wait:
    /// `{id, cmd, since, started, helper, label}` each, `helper` empty for the seat's own. Named by state, never by age
    /// alone: a task whose output file was written lately, one that only waits for somebody else
    /// (`k.machine_wait_commands`), a proven seat waiter, the harness's idle wrapper, one whose own helper is not proven
    /// finished and one whose starter did not read are left out.
    fn quiet_tasks(&mut self, sess: &Path, live: &BTreeMap<String, Shell>, now: f64, k: &Knobs) -> Vec<Value> {
        if k.quiet_task_s <= 0.0 {
            return Vec::new();
        }
        let proc = Path::new("/proc");
        let harness = self.cached_harness_started(sess, proc, k);
        let mut silent: BTreeMap<String, Shell> = BTreeMap::new();
        let mut since = BTreeMap::new();
        for (id, shell) in live {
            if harness.is_some_and(|h| shell.started.is_some_and(|at| at < h)) {
                continue;
            }
            let Ok(printed) = fs::metadata(&shell.output).map(|st| mtime(&st)) else { continue };
            if now - printed < k.quiet_task_s
                || with_children(&shell.pids, proc).iter().any(|p| waits_for_another(*p, proc, &k.machine_wait_commands))
                || !fleetd_tasks::laneboard::own_work_under(&shell.pids, proc)
            {
                continue;
            }
            since.insert(id.clone(), printed);
            silent.insert(id.clone(), shell.clone());
        }
        if silent.is_empty() {
            return Vec::new();
        }
        let deadline = budget_deadline(Instant::now(), k.count_budget_s);
        let Ok((owners, unproven)) = self.shell_owners(sess, &silent, now, Some(deadline), k) else { return Vec::new() };
        let mut out = Vec::new();
        for (id, shell) in &silent {
            let Some(Some(owner)) = owners.get(id) else { continue };
            let own = owner.as_os_str().is_empty();
            // The seat's own task has no helper to be running. Another's is named only when that helper is PROVEN not
            // running, as `holders` asks it: `running` is built from the transcripts this count walked, and those drop any
            // untouched for `k.live_max_age_s`, so a helper older than that stood outside the set and its task read as a
            // finished helper's. Absent from the set, or a verdict that does not read, is not proof it has finished.
            let stop = owner.file_stem().map(|n| n.to_string_lossy().trim_start_matches("agent-").to_owned()).unwrap_or_default();
            let finished = own || self.is_running_at(sess, &stop, owner, None, Some(now), false, false, true, k, Some(deadline)).map(|r| r.0) == Some(false);
            if unproven.contains(id) || !finished || out.len() >= REPORTED_MAX {
                continue;
            }
            let helper = owner.file_stem().map(|n| n.to_string_lossy().trim_start_matches("agent-").to_owned()).unwrap_or_default();
            out.push(json!({"id": id, "cmd": command_of(&shell.pids, proc), "since": since.get(id), "started": shell.started,
                            "helper": if own { String::new() } else { helper }, "label": if own { String::new() } else { label_of(owner) }}));
        }
        out
    }

    /// Whose work `pid`, found in `room`, is: a helper of one of `seats` (`(seat, census payload)`, the sessions the lane
    /// memos count) by the task output it or a parent of it writes, or the session's task itself when no record names its
    /// starter; else one of `asker`'s running helpers, the one whose open command names this room's path whole at its end,
    /// or the only one whose transcript does. None: nothing says whose it is, and the caller says no more than the pid.
    pub fn name_pid(&mut self, seats: &[(String, Value)], asker: &str, pid: i64, room: &str, now: f64, k: &Knobs) -> Option<String> {
        let proc = Path::new("/proc");
        let task = std::iter::successors(Some(pid), |p| stat_field(proc, *p, 1)?.parse().ok().filter(|up| *up > 1))
            .take(OWNER_HOPS)
            .find_map(|p| ["1", "2"].iter().find_map(|fd| task_output(&fs::read_link(proc.join(p.to_string()).join("fd").join(fd)).ok()?)));
        let named = |path: &Path| {
            let id = path.file_stem().map(|n| n.to_string_lossy().trim_start_matches("agent-").to_owned()).unwrap_or_default();
            let label = label_of(path);
            if label.is_empty() { format!("helper {id}") } else { format!("helper {id} ({label})") }
        };
        if let Some((sid, shell)) = &task {
            let of = seats.iter().find_map(|(seat, payload)| {
                session_dir(payload).filter(|s| s.file_name().is_some_and(|n| n.to_string_lossy() == sid.as_str())).map(|s| (seat, s))
            });
            if let Some((seat, sess)) = of {
                let one = BTreeMap::from([(shell.clone(), Shell::default())]);
                let deadline = budget_deadline(Instant::now(), k.count_budget_s);
                let owner = self.shell_owners(&sess, &one, now, Some(deadline), k).ok().and_then(|(mut owners, _)| owners.remove(shell)?);
                // The task block answers the pid: its helper, or the session's own task. What its output says is the
                // answer, so the mention rules below never take the pid on a room another seat's helper merely named.
                return Some(owner.filter(|o| !o.as_os_str().is_empty())
                    .map(|owner| format!("{} of {seat}, task {shell}", named(&owner)))
                    .unwrap_or_else(|| format!("task {shell} of {seat}'s session")));
            }
        }
        let mut said = Vec::new();
        for (seat, payload) in seats.iter().filter(|(seat, _)| seat == asker) {
            let Some(sess) = session_dir(payload) else { continue };
            for (stop, path, read) in self.walk(payload, now, k).unwrap_or_default() {
                if read != Some(true) {
                    continue;
                }
                // The room's path whole, at its END: `fleet-demofc-glm-2` is a room of its own and must not be answered for
                // `fleet-demofc-glm` by a prefix of its path, whatever the command words around it.
                let room_path = Path::new(room);
                let at_end = |text: &str| {
                    let got = Path::new(text);
                    let end = got.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    !end.is_empty() && got.ends_with(room_path)
                };
                let named_room = |text: &str| tail(&path, k.tail_bytes).is_some_and(|lines| lines.iter().any(|l| l.contains(text)));
                let open = self.is_running_at(&sess, &stop, &path, None, Some(now), true, true, true, k, None).map(|r| r.2).unwrap_or_default();
                if open.iter().flatten().any(|text| at_end(text)) {
                    return Some(format!("{} of {seat}, whose open command names this room", named(&path)));
                }
                if named_room(room) {
                    said.push(format!("{} of {seat}, the only running helper that names this room", named(&path)));
                }
            }
        }
        if let [only] = &said[..] {
            return Some(only.clone());
        }
        // Nothing says whose it is: the caller says no more than the pid.
        None
    }

    #[cfg(test)]
    fn is_running(
        &mut self,
        sess: &Path,
        stop: &str,
        path: &Path,
        st: Option<&fs::Metadata>,
        k: &Knobs,
    ) -> Option<(bool, bool, Vec<Vec<String>>)> {
        self.is_running_until(sess, stop, path, st, k, None)
    }

    #[cfg(test)]
    fn is_running_until(
        &mut self,
        sess: &Path,
        stop: &str,
        path: &Path,
        st: Option<&fs::Metadata>,
        k: &Knobs,
        deadline: Option<Instant>,
    ) -> Option<(bool, bool, Vec<Vec<String>>)> {
        self.is_running_at(sess, stop, path, st, None, true, true, true, k, deadline)
    }

    /// One transcript's running verdict.
    #[allow(clippy::too_many_arguments)]
    fn is_running_at(
        &mut self,
        sess: &Path,
        stop: &str,
        path: &Path,
        st: Option<&fs::Metadata>,
        now: Option<f64>,
        age_cap: bool,
        skip_old_bg_scan: bool,
        check_pause: bool,
        k: &Knobs,
        deadline: Option<Instant>,
    ) -> Option<(bool, bool, Vec<Vec<String>>)> {
        let shared = self.shared_walks && now.is_some() && deadline.is_some() && skip_old_bg_scan && check_pause;
        if shared {
            let sig = shared_sig(stop, k);
            if let Some(hit) = shared_walk_get(sess, path, age_cap, sig) {
                hit.restore(self, path);
                return Some(hit.read);
            }
            let out = self.is_running_at_walk(sess, stop, path, st, now, age_cap, skip_old_bg_scan, check_pause, k, deadline);
            // An unread answer is never kept: it is the walk's UNKNOWN, retried live next time.
            if let Some(read) = out.clone() {
                shared_walk_keep(sess, path, age_cap, sig, read, self);
                #[cfg(test)]
                SHARED_WALK_WALKS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
            return out;
        }
        self.is_running_at_walk(sess, stop, path, st, now, age_cap, skip_old_bg_scan, check_pause, k, deadline)
    }

    #[allow(clippy::too_many_arguments)]
    fn is_running_at_walk(
        &mut self,
        sess: &Path,
        stop: &str,
        path: &Path,
        st: Option<&fs::Metadata>,
        now: Option<f64>,
        age_cap: bool,
        skip_old_bg_scan: bool,
        check_pause: bool,
        k: &Knobs,
        deadline: Option<Instant>,
    ) -> Option<(bool, bool, Vec<Vec<String>>)> {
        let owned = if st.is_none() { fs::metadata(path).ok() } else { None };
        let meta = st.or(owned.as_ref());
        let stamp = meta.map(file_stamp);
        let file_mtime = meta.map(mtime);
        let pause_now = now.unwrap_or_else(fleetd_infra::time::now_epoch);
        let old_silent = file_mtime.is_some_and(|m| pause_now - m >= k.live_max_age_s);
        if age_cap && old_silent {
            return Some((false, false, Vec::new()));
        }
        let subagents_dir = sess.join("subagents");
        let mut paused_memo: Option<bool> = (!check_pause).then_some(false);
        let is_paused = |memo: &mut Option<bool>| -> bool {
            *memo.get_or_insert_with(|| {
                let Some(at) = file_mtime else { return false };
                let stop_cfg = k.stop_settings();
                paused_for_own_work_at(&subagents_dir, stop, at, pause_now, &stop_cfg, deadline)
            })
        };
        if let Some(s) = stamp {
            if let Some(&(kept, waiting)) = self.settled.get(path) {
                if kept == s {
                    return Some((false, waiting, Vec::new()));
                }
            }
            if let Some(waiting) = lookup_settled_walk(path, s, k.tail_bytes, &k.interrupt_marker) {
                self.tails.remove(path);
                keep_within(&mut self.settled, SETTLED_MAX, path.to_path_buf(), (s, waiting));
                return Some((false, waiting, Vec::new()));
            }
            if (finished_record(path, meta) && !is_paused(&mut paused_memo)) || self.flow_ended(path, meta) {
                self.tails.remove(path);
                evict_planner_tail(path);
                keep_within(&mut self.settled, SETTLED_MAX, path.to_path_buf(), (s, false));
                return Some((false, false, Vec::new()));
            }
        }
        // 3. THEN the tail (and incremental `BgStartStore` open background shells).
        let mut walk = match stamp.and_then(|s| {
            self.tails.get(path).filter(|m| {
                m.stamp == s
                    && m.tail_bytes == k.tail_bytes
                    && m.interrupt_marker == k.interrupt_marker
                    && m.asked_min_stood_s == k.asked_min_stood_s.to_bits()
            })
        }) {
            Some(memo) => memo.walk.clone(),
            None => {
                let lines = tail(path, k.tail_bytes)?;
                let mut w = tail_walk(&lines, k);
                if w.ended
                    && !w.interrupted
                    && w.shells.is_empty()
                    && !is_paused(&mut paused_memo)
                    && !(old_silent && skip_old_bg_scan)
                {
                    match open_bg_shells_cached(path, deadline) {
                        OpenBgLookup::Open(open) if !open.is_empty() => {
                            w.shells = open;
                            w.running = true;
                            w.waiting = true;
                        }
                        OpenBgLookup::Open(_) => {}
                        OpenBgLookup::TimedOut | OpenBgLookup::Unread => return None,
                    }
                }
                if let Some(s) = stamp {
                    if !w.running && !is_paused(&mut paused_memo) {
                        record_settled_walk(path, s, k.tail_bytes, &k.interrupt_marker, w.waiting);
                    } else if w.running {
                        keep(
                            &mut self.tails,
                            path.to_path_buf(),
                            TailMemo {
                                stamp: s,
                                tail_bytes: k.tail_bytes,
                                interrupt_marker: k.interrupt_marker.clone(),
                                asked_min_stood_s: k.asked_min_stood_s.to_bits(),
                                walk: w.clone(),
                            },
                        );
                    }
                }
                w
            }
        };
        let paused_hold = walk.ended && !walk.interrupted && walk.shells.is_empty() && is_paused(&mut paused_memo);
        if paused_hold {
            walk.running = true;
            walk.waiting = true;
        }
        let done = walk.running
            && ((finished_record(path, meta) && !is_paused(&mut paused_memo)) || self.flow_ended(path, meta));
        let running = if !walk.running || done || self.before_harness_cached(sess, path, meta, k) == Some(true) {
            false
        } else if paused_hold {
            true
        } else {
            let parent = parent_transcript(sess);
            !self.notified_until(&parent, stop, walk.newest.as_deref(), k, deadline)
        };
        if !running {
            self.tails.remove(path);
            evict_planner_tail(path);
            if let Some(s) = stamp {
                keep_within(&mut self.settled, SETTLED_MAX, path.to_path_buf(), (s, walk.waiting));
            }
        } else {
            self.settled.remove(path);
        }
        Some((running, walk.waiting, walk.open))
    }

    /// Did the Workflow run that started this helper write that it ended (`result` or `failed` in the `journal.jsonl` beside
    /// its transcript)? Such a helper hands back its answer by a tool, so its transcript ends on a tool's result and reads
    /// as running until `live_max_age_s`; its `.meta.json` never carries `finished`. Only a row's kind and helper id are
    /// kept, and only what the journal gained is read.
    fn flow_ended(&mut self, path: &Path, meta: Option<&fs::Metadata>) -> bool {
        #[derive(serde::Deserialize)]
        struct Row {
            r#type: String,
            #[serde(rename = "agentId")]
            agent: String,
        }
        const FLOW_JOURNAL_CHUNK: usize = 64 << 10;
        const FLOW_JOURNAL_LINE_MAX: usize = 256 << 10;
        let Some(flow) = path.parent().filter(|d| d.parent().and_then(Path::file_name).is_some_and(|n| n == "workflows")) else { return false };
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        let Some(id) = name.strip_prefix("agent-").and_then(fleetd_infra::transcript::stem) else { return false };
        let journal = flow.join("journal.jsonl");
        let Ok((mut f, st)) = open_regular(&journal) else { return false };
        // A helper whose transcript was written past the journal's mtime + slack is still alive (mirrors finished_record).
        let own = match meta {
            Some(s) => mtime(s),
            None => match fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file()) {
                Some(s) => mtime(&s),
                None => return false,
            },
        };
        if own > mtime(&st) + META_SLACK_S {
            return false;
        }
        let stamp = file_stamp(&st);
        if self.flows.get(&journal).is_none_or(|(kept, ..)| *kept != stamp) {
            let (mut read, mut ended) = match self.flows.remove(&journal) {
                Some((kept, read, ended)) if (kept.dev, kept.ino) == (stamp.dev, stamp.ino) && st.len() > kept.len => (read, ended),
                _ => (0, HashSet::new()),
            };
            if f.seek(SeekFrom::Start(read)).is_err() {
                return false;
            }
            let mut left = st.len().saturating_sub(read);
            let mut chunk = vec![0u8; FLOW_JOURNAL_CHUNK];
            let mut line = Vec::new();
            let mut overflow = false;
            let mut line_bytes: u64 = 0;
            while left > 0 {
                let want = (left as usize).min(chunk.len());
                let Ok(n) = f.read(&mut chunk[..want]) else { return false };
                if n == 0 {
                    break;
                }
                left -= n as u64;
                for &b in &chunk[..n] {
                    line_bytes += 1;
                    if b == b'\n' {
                        if !overflow {
                            if let Ok(row) = serde_json::from_slice::<Row>(&line) {
                                match row.r#type.as_str() {
                                    "result" | "failed" => ended.insert(row.agent),
                                    _ => ended.remove(&row.agent),
                                };
                            }
                        }
                        read += line_bytes;
                        line.clear();
                        overflow = false;
                        line_bytes = 0;
                    } else if !overflow {
                        if line.len() < FLOW_JOURNAL_LINE_MAX {
                            line.push(b);
                        } else {
                            line.clear();
                            overflow = true;
                        }
                    }
                }
            }
            keep(&mut self.flows, journal.clone(), (stamp, read, ended));
        }
        self.flows.get(&journal).is_some_and(|(.., ended)| ended.contains(id))
    }

    /// Cached earliest start time of any live harness holding `sess`: reuses the lookup within `k.shell_snapshot_s`,
    /// caches empty misses (`vec![]`) for `max(k.shell_snapshot_s, 15s)` backed by a single shared `/proc` `--resume`
    /// index across all sessions, and past that window verifies previously proven live PIDs via `/proc/<pid>/stat`
    /// field 19 (~150 B each) instead of re-walking every `/proc/*/cmdline`. `shell_snapshot_s <= 0` bypasses the cache.
    fn cached_harness_started(&mut self, sess: &Path, proc: &Path, k: &Knobs) -> Option<f64> {
        let min_started = |live: &Option<Vec<HarnessEntry>>| {
            live.as_ref()?.iter().map(|(_, at, _)| *at).reduce(f64::min)
        };
        if k.shell_snapshot_s <= 0.0 {
            self.harness_walks += 1;
            return harness_started(sess, proc);
        }
        let resume_ttl_s = k.shell_snapshot_s.max(RESUME_INDEX_MIN_TTL_S);
        let key = (sess.to_path_buf(), proc.to_path_buf());
        if let Some(entry) = self.harnesses.get_mut(&key) {
            let elapsed = entry.at.elapsed().as_secs_f64();
            if elapsed < k.shell_snapshot_s {
                return min_started(&entry.live);
            }
            if let Some(live) = &entry.live {
                if live.is_empty() {
                    if elapsed < resume_ttl_s {
                        return None;
                    }
                } else if live
                    .iter()
                    .all(|(pid, _, ticks)| stat_field(proc, *pid, 19).as_deref() == Some(ticks.as_str()))
                {
                    entry.at = Instant::now();
                    return min_started(&entry.live);
                }
            }
        }
        self.harness_walks += 1;
        let live = self.live_harnesses_with_ticks_cached(sess, proc, resume_ttl_s);
        let ans = min_started(&live);
        keep(&mut self.harnesses, key, HarnessCache { at: Instant::now(), live });
        ans
    }

    fn live_harnesses_with_ticks_cached(&mut self, sess: &Path, proc: &Path, resume_ttl_s: f64) -> Option<Vec<HarnessEntry>> {
        let projects = sess.parent()?.parent()?;
        if projects.file_name()? != "projects" {
            return None;
        }
        let sid = sess.file_name()?.to_string_lossy().into_owned();
        let out = registry_harnesses_with_ticks(&sid, proc, projects)?;
        if !out.is_empty() {
            return Some(out);
        }
        self.harnesses_from_resume_cached(&sid, proc, projects, resume_ttl_s)
    }

    fn harnesses_from_resume_cached(
        &mut self,
        sid: &str,
        proc: &Path,
        projects: &Path,
        resume_ttl_s: f64,
    ) -> Option<Vec<HarnessEntry>> {
        let fresh = self
            .resume_index
            .as_ref()
            .is_some_and(|idx| idx.proc == proc && idx.at.elapsed().as_secs_f64() < resume_ttl_s);
        if !fresh {
            self.resume_proc_walks += 1;
            let mut prev_envs: HashMap<(i64, String), PathBuf> = HashMap::new();
            if let Some(prev) = self.resume_index.as_ref().filter(|idx| idx.proc == proc) {
                if let Some(map) = &prev.by_sid {
                    for procs in map.values() {
                        for rp in procs {
                            prev_envs.insert((rp.pid, rp.ticks.clone()), rp.config_dir.clone());
                        }
                    }
                }
            }
            let by_sid = scan_resume_index_with_prev(proc, current_effective_uid(), &prev_envs);
            self.resume_index = Some(ResumeIndex {
                proc: proc.to_path_buf(),
                at: Instant::now(),
                by_sid,
            });
        }
        let idx = self.resume_index.as_mut()?;
        let map = idx.by_sid.as_mut()?;
        let Some(entries) = map.get_mut(sid) else {
            return Some(Vec::new());
        };
        entries.retain(|rp| stat_field(proc, rp.pid, 19).as_deref() == Some(rp.ticks.as_str()));
        let matched = entries
            .iter()
            .filter(|rp| same_home(&rp.config_dir.join("projects"), projects))
            .map(|rp| (rp.pid, rp.started, rp.ticks.clone()))
            .collect();
        Some(matched)
    }

    fn before_harness_cached(&mut self, sess: &Path, path: &Path, st: Option<&fs::Metadata>, k: &Knobs) -> Option<bool> {
        let started = self.cached_harness_started(sess, Path::new("/proc"), k)?;
        let m = match st {
            Some(s) => mtime(s),
            None => mtime(&fs::metadata(path).ok()?),
        };
        Some(m < started)
    }

    /// Did the parent record a stop of `agent` at or after `since`?
    #[cfg(test)]
    fn notified(&mut self, main: &Path, agent: &str, since: Option<&str>, k: &Knobs) -> bool {
        self.notified_until(main, agent, since, k, None)
    }

    fn notified_until(&mut self, main: &Path, agent: &str, since: Option<&str>, k: &Knobs, deadline: Option<Instant>) -> bool {
        let Some(since) = since.filter(|s| !s.is_empty()) else {
            return false;
        };
        self.stop_ts_since(main, agent, Some(since), k, deadline)
            .is_some_and(|found| found.as_str() >= since)
    }

    /// The newest stop envelope's stamp for `agent` in the parent transcript, from the parent's one stop index: the bytes
    /// the parent gained since the index last read are read and indexed, and nothing before them is read again.
    #[cfg(test)]
    fn stop_ts(&mut self, main: &Path, agent: &str, k: &Knobs) -> Option<String> {
        self.stop_ts_since(main, agent, None, k, None)
    }

    fn stop_ts_since(
        &mut self,
        main: &Path,
        agent: &str,
        since: Option<&str>,
        k: &Knobs,
        deadline: Option<Instant>,
    ) -> Option<String> {
        let bound = since.map_or(StopSince::Any, StopSince::Timestamp);
        match lookup_parent_stop(
            main,
            agent,
            bound,
            &k.stop_statuses,
            &k.waiting_marker,
            k.notify_window_bytes,
            deadline,
        ) {
            StopLookup::Stopped(_, ts) => Some(ts),
            StopLookup::NotStopped | StopLookup::TimedOut => None,
        }
    }

    /// Did `path` start background shell `shell`, in its last `window` bytes when first read? None when it does not read.
    /// From the transcript's one start index (`BgStartStore`): what it gained since it was last read is read, nothing else.
    #[cfg(test)]
    fn shell_started(&mut self, path: &Path, window: u64, shell: &str, max: usize) -> Option<bool> {
        self.shell_started_since(path, window, shell, None, max, None).ok().flatten()
    }

    fn shell_started_since(
        &mut self,
        path: &Path,
        window: u64,
        shell: &str,
        started: Option<f64>,
        max: usize,
        deadline: Option<Instant>,
    ) -> Result<Option<bool>, Unread> {
        match self.starts.shell_started(path, window, shell, started, OWNER_SLACK_S, max, deadline) {
            BgStartLookup::Found(yes) => Ok(Some(yes)),
            BgStartLookup::TimedOut => Err(Unread("budget".into())),
            BgStartLookup::Unread => Ok(None),
        }
    }

    /// Cached earliest head timestamp of `path` (up to `FIRST_TS_PROBE_BYTES`), returning `None` on unreadable files or
    /// missing timestamps (fail-open so callers never skip an unreadable or un-timestamped transcript).
    fn transcript_head_ts(&mut self, path: &Path) -> Option<f64> {
        let (mut f, st) = open_regular(path).ok()?;
        let stamp = file_stamp(&st);
        if let Some(&(kept, ts)) = self.head_ts.get(path) {
            if kept == stamp {
                return ts;
            }
        }
        let end = st.len();
        let probe_len = end.min(FIRST_TS_PROBE_BYTES);
        let bytes = read_at(&mut f, 0, probe_len)?;
        let ts = first_head_ts(&bytes, probe_len < end).filter(|&ht| ht <= mtime(&st) + OWNER_SLACK_S);
        keep(&mut self.head_ts, path.to_path_buf(), (stamp, ts));
        ts
    }

    /// The session's live background shells from one pass over the process table, the pass reused by every count within `Knobs::shell_snapshot_s` of it.
    pub fn held_shells(&mut self, sid: &str, k: &Knobs) -> std::io::Result<BTreeMap<String, Shell>> {
        Ok(self.held_table(k)?.get(sid).cloned().unwrap_or_default())
    }

    /// Take a pass begun after this call, whatever the window holds: for a reader that ends a harness on the answer, where a
    /// shell started since the shared pass would be lost work. Every other reader answers from the window's pass.
    pub fn look_again(&mut self) -> std::io::Result<()> {
        self.walks += 1;
        self.procs = Some(shared_holders(0.0)?);
        Ok(())
    }

    /// Every session's live background shells, from the pass [`Census::held_shells`] shares.
    fn held_table(&mut self, k: &Knobs) -> std::io::Result<&Holders> {
        let fresh = self.procs.as_ref().is_some_and(|(at, _)| at.elapsed().as_secs_f64() < k.shell_snapshot_s);
        if !fresh {
            self.walks += 1;
            self.procs = Some(shared_holders(k.shell_snapshot_s)?);
        }
        self.procs.as_ref().map(|(_, all)| all.as_ref()).ok_or_else(|| std::io::Error::other("no process-table pass"))
    }

    /// Whether the message `payload` sends wakes a finished helper of its session: the addressee (`tool_input.to`, else
    /// `recipient`) has a transcript there and is proven not running. An address that is no helper's, or a tail that does
    /// not read, wakes nothing we know of.
    pub fn resumes(&mut self, payload: &Value, k: &Knobs) -> bool {
        let input = &payload["tool_input"];
        // Devin's helper tool names the finished helper it wakes.
        if payload["tool_name"] == fleetd_seats::seathooks::DEVIN_SPAWN {
            return input["resume"].as_str().is_some_and(|id| !id.trim().is_empty());
        }
        let to = input["to"].as_str().or_else(|| input["recipient"].as_str()).filter(|t| !t.contains(['/', '\0']));
        session_dir(payload).is_some_and(|sess| self.agent_alive(&with_ext(&sess, "jsonl"), to, k) == Some(false))
    }

    /// What the helper the message `payload` sends goes to held at its last answer: the newest usage in the last
    /// `k.tail_bytes` of its transcript, input and output. None where the tail holds none or does not read.
    pub fn held_tokens(payload: &Value, k: &Knobs) -> Option<i64> {
        let to = payload["tool_input"]["to"].as_str().filter(|t| !t.is_empty() && !t.contains(['/', '\0']))?;
        let (path, _) = fleetd_infra::transcript::in_folder(&session_dir(payload)?.join("subagents"), &format!("agent-{to}"))?;
        let lines = tail(&path, k.tail_bytes)?;
        lines.iter().rev().filter(|l| l.contains("\"usage\"")).find_map(|line| {
            let row: Value = serde_json::from_str(line).ok()?;
            let usage = &row["message"]["usage"];
            let read: i64 = ["input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens"].iter().filter_map(|key| usage[*key].as_i64()).sum();
            // A row written while its answer still ran holds no input yet: the one before it says more.
            (row["type"] == "assistant" && read > 0).then(|| read + usage["output_tokens"].as_i64().unwrap_or(0))
        })
    }

    pub fn agent_alive(&mut self, transcript: &Path, agent: Option<&str>, k: &Knobs) -> Option<bool> {
        let plain = fleetd_infra::transcript::plain_name(transcript);
        let sess = plain.to_str()?.strip_suffix(".jsonl").map(PathBuf::from)?;
        let agent = agent.filter(|a| !a.is_empty())?;
        let (path, st) = fleetd_infra::transcript::in_folder(&sess.join("subagents"), &format!("agent-{agent}"))?;
        self.is_running_at(&sess, agent, &path, Some(&st), None, false, false, true, k, None).map(|r| r.0)
    }

    /// [`Census::agent_alive`] as a restart or a fold switch waits on it: a helper is also gone once it shows no sign
    /// of life. With no transcript left, its `agent-<id>.meta.json` says so by `finished`, or by standing unwritten for
    /// `subagent_cap.live_max_age_s`. A transcript that stood that long reads as ended too, unless a call or background
    /// shell of it is open. None (UNKNOWN) with no file of the helper at all, or a fresh meta alone.
    pub fn helper_alive(&mut self, transcript: &Path, agent: Option<&str>, k: &Knobs) -> Option<bool> {
        let plain = fleetd_infra::transcript::plain_name(transcript);
        let sess = plain.to_str()?.strip_suffix(".jsonl").map(PathBuf::from)?;
        let agent = agent.filter(|a| !a.is_empty())?;
        let dir = sess.join("subagents");
        let now = fleetd_infra::time::UtcTimestamp::now()?.as_unix_f64();
        let silent = |st: &fs::Metadata| k.live_max_age_s > 0.0 && now - mtime(st) >= k.live_max_age_s;
        let Some((path, st)) = fleetd_infra::transcript::in_folder(&dir, &format!("agent-{agent}")) else {
            let meta = dir.join(format!("agent-{agent}.meta.json"));
            let st = fs::symlink_metadata(&meta).ok().filter(|m| m.file_type().is_file())?;
            let done = fleetd_infra::filecache::read_bounded(&meta, FINISHED_META_MAX_BYTES).ok()
                .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
                .is_some_and(|d| d.get("finished") == Some(&Value::Bool(true)));
            return (done || silent(&st)).then_some(false);
        };
        let (running, waiting, open) = self.is_running_at(&sess, agent, &path, Some(&st), Some(now), false, false, true, k, None)?;
        let parked = waiting || self.tails.get(&path).is_some_and(|m| !m.walk.shells.is_empty());
        Some(running && !(open.is_empty() && !parked && silent(&st)))
    }

    pub fn prefix_census(&mut self, transcript: &Path, sessions: &BTreeSet<String>, k: &Knobs, proc: &Path) -> Option<Vec<String>> {
        let folder = transcript.parent()?;
        let own = transcript.file_name()?.to_str().and_then(fleetd_infra::transcript::stem)?;
        let mut harnesses: BTreeMap<&str, Vec<(i64, f64)>> = BTreeMap::new();
        for sid in sessions {
            harnesses.insert(sid, live_harnesses(&folder.join(sid), proc)?);
        }
        if harnesses.get(own).is_none_or(Vec::is_empty) {
            return None;
        }
        let held = |sid: &str| harnesses.get(sid).is_some_and(|h| !h.is_empty());
        let pids: BTreeSet<i64> = harnesses.values().flatten().map(|(pid, _)| *pid).collect();
        let bound = harnesses.values().flatten().map(|(_, at)| *at).reduce(f64::min)?;
        let mut found = Vec::new();
        for (sid, shells) in self.held_table(k).ok()? {
            for (id, shell) in shells {
                let ours = held(sid) || shell.pids.iter().any(|p| descends(*p, &pids, proc));
                if ours && fleetd_tasks::laneboard::own_work_under(&shell.pids, proc) {
                    found.push(format!("shell {id} of session {sid} (pid {})", shell.pids.first().copied().unwrap_or_default()));
                }
            }
        }
        for sid in sessions {
            let sess = folder.join(sid);
            for (dir, flow) in transcript_folders(&sess).ok()? {
                let entries = match fs::read_dir(&dir) {
                    Ok(e) => e,
                    // The ordinary directory is optional; a discovered Workflow directory must read.
                    Err(e) if flow.is_empty() && e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return None,
                };
                let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
                for entry in entries {
                    let entry = entry.ok()?;
                    let name = entry.file_name().to_string_lossy().into_owned();
                    let Some(id) = name.strip_prefix("agent-").and_then(fleetd_infra::transcript::stem) else { continue };
                    let path = entry.path();
                    if !fleetd_infra::transcript::is_packed(&path) || !by_id.contains_key(id) {
                        by_id.insert(id.to_owned(), path);
                    }
                }
                for (id, path) in by_id {
                    let st = fs::metadata(&path).ok()?;
                    if mtime(&st) < bound {
                        continue;
                    }
                    let stop = format!("{flow}{id}");
                    match self.is_running_at(&sess, &stop, &path, Some(&st), None, false, false, true, k, None).map(|r| r.0) {
                        Some(true) => found.push(format!("agent {stop} of session {sid}")),
                        Some(false) => {}
                        None => {
                            return None;
                        }
                    }
                }
            }
        }
        Some(found)
    }

    fn holders(
        &mut self,
        sess: &Path,
        now: f64,
        running: &BTreeSet<PathBuf>,
        deadline: Option<Instant>,
        k: &Knobs,
        why: &mut Map<String, Value>,
    ) -> Result<Option<BTreeMap<PathBuf, Vec<String>>>, Unread> {
        self.holders_mode(sess, now, running, deadline, k, true, why)
    }

    #[allow(clippy::too_many_arguments)]
    fn holders_mode(
        &mut self,
        sess: &Path,
        now: f64,
        running: &BTreeSet<PathBuf>,
        deadline: Option<Instant>,
        k: &Knobs,
        age_cap: bool,
        why: &mut Map<String, Value>,
    ) -> Result<Option<BTreeMap<PathBuf, Vec<String>>>, Unread> {
        let sid = sess.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let mut live = match self.held_shells(&sid, k) {
            Ok(live) => live,
            Err(e) => {
                set(why, "process-table", "the process table (/proc task-output holders)", &format!("did not list ({e})"));
                return Ok(None);
            }
        };
        if let Some(started) = self.cached_harness_started(sess, Path::new("/proc"), k) {
            live.retain(|_, s| s.started.is_none_or(|at| at >= started));
        }
        if live.is_empty() {
            return Ok(Some(BTreeMap::new()));
        }
        let (owners, unproven) = self.shell_owners_for(sess, &live, now, deadline, k, Some(running))?;
        if !unproven.is_empty() {
            set(why, "shell-owners", "the shell owner search", &format!("{} live shell(s) whose starting transcript did not read whole", unproven.len()));
            return Ok(None);
        }
        let mut out: BTreeMap<PathBuf, Vec<String>> = BTreeMap::new();
        let mut skip: BTreeSet<PathBuf> = running.clone();
        let base = sess.join("subagents");
        for (shell, owner) in owners {
            let Some(owner) = owner.filter(|o| !o.as_os_str().is_empty()) else { continue };
            if skip.contains(&owner) {
                continue;
            }
            if !out.contains_key(&owner) {
                let rel = owner.strip_prefix(&base).map(|r| r.to_string_lossy().into_owned()).unwrap_or_default();
                let rel = rel.strip_suffix(".zst").unwrap_or(&rel);
                let rel = rel.strip_suffix(".jsonl").unwrap_or(rel);
                let rel = rel.strip_prefix("workflows/").unwrap_or(rel);
                let stop = rel.replacen("agent-", "", 1);
                if self.is_running_at(sess, &stop, &owner, None, Some(now), age_cap, true, false, k, deadline).map(|r| r.0) != Some(false) {
                    skip.insert(owner);
                    continue;
                }
            }
            out.entry(owner).or_default().push(shell);
        }
        Ok(Some(out))
    }

    #[allow(clippy::type_complexity)]
    fn shell_owners(
        &mut self,
        sess: &Path,
        live: &BTreeMap<String, Shell>,
        now: f64,
        deadline: Option<Instant>,
        k: &Knobs,
    ) -> Result<(BTreeMap<String, Option<PathBuf>>, Vec<String>), Unread> {
        self.shell_owners_for(sess, live, now, deadline, k, None)
    }

    /// Shell-owner resolution with optional `skip_running`: when `Some(running)` (used by `holders()`), transcripts
    /// already counted in `running` are not scanned (and `owners` is not poisoned as parent-owned while a running
    /// candidate was skipped, so a running subagent that finishes later while its shell stays live is attributed on
    /// the next recount), and `parent_started` is skipped when the finished-agent search is complete.
    #[allow(clippy::type_complexity)]
    fn shell_owners_for(
        &mut self,
        sess: &Path,
        live: &BTreeMap<String, Shell>,
        now: f64,
        deadline: Option<Instant>,
        k: &Knobs,
        skip_running: Option<&BTreeSet<PathBuf>>,
    ) -> Result<(BTreeMap<String, Option<PathBuf>>, Vec<String>), Unread> {
        let (mut owners, mut unproven) = (BTreeMap::new(), Vec::new());
        let mut listing: Option<Option<Vec<(PathBuf, f64, u64)>>> = None;
        for (shell, got) in live {
            let key = (sess.to_path_buf(), shell.clone());
            let mut owner = self.owners.get(&key).cloned();
            if owner.is_none() {
                if let Some(running) = skip_running {
                    if let Some(p) = running.iter().find(|p| {
                        self.tails
                            .get(*p)
                            .is_some_and(|m| m.walk.shells.iter().any(|s| s == shell))
                    }) {
                        owner = Some(p.clone());
                        keep_within(&mut self.owners, k.shell_memo_max, key.clone(), p.clone());
                    }
                }
            }
            if owner.is_none() {
                let list = listing.get_or_insert_with(|| every_transcript(sess)).clone();
                let started = got.started;
                let mut skipped_running: Vec<(PathBuf, u64)> = Vec::new();
                let mut eligible: Vec<(PathBuf, f64, u64)> = Vec::new();
                for (path, m, len) in list.clone().unwrap_or_default() {
                    if m < started.unwrap_or(0.0) - OWNER_SLACK_S {
                        continue;
                    }
                    if skip_running.is_some_and(|r| r.contains(&path)) {
                        skipped_running.push((path, len));
                        continue;
                    }
                    eligible.push((path, m, len));
                }
                let aged = started.is_some_and(|s| now - s >= YOUNG_S);
                let candidate_bytes: u64 = eligible
                    .iter()
                    .take(k.shell_search_max)
                    .map(|(_, _, len)| *len)
                    .chain(if aged { skipped_running.as_slice() } else { &[] }.iter().map(|(_, len)| *len))
                    .fold(0u64, u64::saturating_add);
                let mut checked_parent = false;
                if candidate_bytes > PARENT_WINDOW {
                    checked_parent = true;
                    if self.parent_started_since(sess, shell, started, k.shell_memo_max, deadline)? {
                        owner = Some(PathBuf::new());
                    }
                }
                let mut complete = list.is_some() && eligible.len() <= k.shell_search_max;
                if owner.is_none() {
                    for (path, _, _) in eligible.iter().take(k.shell_search_max) {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            return Err(Unread("budget".into()));
                        }
                        if let Some(se) = started {
                            if self.transcript_head_ts(path).is_some_and(|ht| ht > se + OWNER_SLACK_S) {
                                continue;
                            }
                        }
                        match self.shell_started_since(path, u64::MAX, shell, started, k.shell_memo_max, deadline)? {
                            None => complete = false,
                            Some(true) => {
                                owner = Some(path.clone());
                                break;
                            }
                            Some(false) => {}
                        }
                    }
                }
                let mut any_skipped = !skipped_running.is_empty();
                if owner.is_none() && complete && aged && any_skipped {
                    let mut running_complete = true;
                    for (path, _) in &skipped_running {
                        if deadline.is_some_and(|d| Instant::now() >= d) {
                            return Err(Unread("budget".into()));
                        }
                        if let Some(se) = started {
                            if self.transcript_head_ts(path).is_some_and(|ht| ht > se + OWNER_SLACK_S) {
                                continue;
                            }
                        }
                        match self.shell_started_since(path, u64::MAX, shell, started, k.shell_memo_max, deadline)? {
                            None => running_complete = false,
                            Some(true) => {
                                owner = Some(path.clone());
                                break;
                            }
                            Some(false) => {}
                        }
                    }
                    if running_complete {
                        any_skipped = false;
                    }
                }
                let age_settled = complete && aged;
                let need_parent = owner.is_none() && !checked_parent && (!complete || (skip_running.is_none() && !age_settled));
                if need_parent && self.parent_started_since(sess, shell, started, k.shell_memo_max, deadline)? {
                    owner = Some(PathBuf::new());
                }
                if let Some(o) = &owner {
                    keep_within(&mut self.owners, k.shell_memo_max, key, o.clone());
                } else if !any_skipped && age_settled {
                    owner = Some(PathBuf::new());
                    keep_within(&mut self.owners, k.shell_memo_max, key, PathBuf::new());
                } else if !complete {
                    unproven.push(shell.clone());
                }
            }
            owners.insert(shell.clone(), owner);
        }
        Ok((owners, unproven))
    }

    /// Did the session's own transcript start this shell?
    fn parent_started_since(
        &mut self,
        sess: &Path,
        shell: &str,
        started: Option<f64>,
        max: usize,
        deadline: Option<Instant>,
    ) -> Result<bool, Unread> {
        Ok(self.shell_started_since(&with_ext(sess, "jsonl"), PARENT_WINDOW, shell, started, max, deadline)? == Some(true))
    }
}

fn set(why: &mut Map<String, Value>, reader: &str, what: &str, how: &str) {
    why.insert("reader".into(), json!(reader));
    why.insert("what".into(), json!(what));
    why.insert("how".into(), json!(how));
}

/// The spawn door's unexpired lane reservations: read and pruned under the record's one lock
/// (`fleetd_infra::spawnreserve::takes`), so a count never reads a take a launch is writing. `Err` when it does not read.
fn reserve_takes(state_root: &std::path::Path, ttl: f64, now: f64) -> Result<Vec<fleetd_infra::spawnreserve::Take>, String> {
    fleetd_infra::spawnreserve::takes(state_root, ttl, now)
}

/// Python's `%g` of a budget in seconds.
fn py_g(x: f64) -> String {
    let s = format!("{x}");
    s.strip_suffix(".0").map_or(s.clone(), str::to_owned)
}

/// Why a reader phase did not read, in the same words the census's own `why.how` uses: the budget's own line (naming the
/// setting), or the folder/name that did not list. `walked` is the count the reader carries (None where the phase stopped
/// before it could say, so no count is invented).
fn unread_words(what: String, start: Instant, walked: Option<u64>, k: &Knobs) -> String {
    if what == "budget" {
        let ms = start.elapsed().as_millis();
        let key = if OWN_BUDGET_S.get().is_some() { "runnext.count_budget_s" } else { "subagent_cap.count_budget_s" };
        return match walked {
            Some(n) => format!(
                "passed {key} ({} s) after {ms} ms, {n} transcripts in",
                py_g(k.count_budget_s)
            ),
            None => format!("passed {key} ({} s) after {ms} ms", py_g(k.count_budget_s)),
        };
    }
    format!("{what} did not list")
}

/// A shell half that did not read: `shells_why` naming it, never an empty `shells` list read as zero shells.
fn unread_half(why: String) -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("shells_why".into(), json!(why));
    out
}

fn with_ext(p: &Path, ext: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(".");
    s.push(ext);
    PathBuf::from(s)
}

pub fn session_dir(payload: &Value) -> Option<PathBuf> {
    let path = payload.get("transcript_path").and_then(Value::as_str).filter(|p| !p.is_empty())?;
    let here = Path::new(path).parent().unwrap_or(Path::new(""));
    if here.file_name().is_some_and(|n| n == "subagents") {
        return here.parent().map(Path::to_path_buf);
    }
    if let Some(sid) = payload
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty() && *s != "." && *s != ".." && !s.contains(['/', '\\', '\0']))
    {
        return Some(here.join(sid));
    }
    let plain = fleetd_infra::transcript::plain_name(Path::new(path));
    plain.to_str()?.strip_suffix(".jsonl").map(PathBuf::from)
}

fn unread_harness(path: &str) -> Option<&'static str> {
    // Cursor and Grok: `agent-transcripts/<id>/<id>.jsonl`, its helpers in `agent-transcripts/<id>/subagents/`.
    if path.split('/').any(|part| part == "agent-transcripts") {
        return Some("a Cursor or Grok session keeps its children outside the subagents tree this census reads");
    }
    let mut head = [0u8; 256];
    // No-follow and non-blocking, regular files only: a FIFO here would hang the census, a link would read elsewhere.
    let n = open_regular(Path::new(path)).and_then(|(mut f, _)| f.read(&mut head)).ok()?;
    let head = String::from_utf8_lossy(&head[..n]);
    let first = head.split('\n').next().unwrap_or_default();
    let codex = first.starts_with('{')
        && first.find("\"type\":").is_some_and(|at| at <= 201 && first[at + 7..].trim_start().starts_with("\"session_meta\""));
    codex.then_some("a native Codex rollout keeps its children outside the subagents tree this census reads")
}

/// Open a regular file without following a symlink or blocking on a FIFO.
fn open_regular(path: &Path) -> std::io::Result<(fs::File, fs::Metadata)> {
    if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
        let f = fleetd_infra::transcript::open_own(path)?;
        let st = f.metadata()?;
        return Ok((f, st));
    }
    let f = fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true)?;
    let st = f.metadata()?;
    st.file_type().is_file().then_some((f, st)).ok_or_else(|| std::io::ErrorKind::InvalidInput.into())
}

const PLANNER_TAIL_CAP: usize = 1024;
const PLANNER_TAIL_MAX_BYTES: usize = 16 << 20;
const PLANNER_TAIL_MAX_ENTRY: usize = 1 << 20;
const PLANNER_TAIL_PROBE: usize = 64;

struct PlannerTailEntry {
    stamp: FileStamp,
    window_start: u64,
    tail_probe: Vec<u8>,
    bytes: Vec<u8>,
}

#[derive(Default)]
struct PlannerTailCache {
    total_bytes: usize,
    entries: Vec<(PathBuf, PlannerTailEntry)>,
}

impl PlannerTailCache {
    fn evict(&mut self, path: &Path) {
        if let Some(pos) = self.entries.iter().position(|(p, _)| p == path) {
            let (_, old) = self.entries.remove(pos);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.capacity());
        }
    }

    fn put(&mut self, path: PathBuf, entry: PlannerTailEntry) {
        self.evict(&path);
        let cap = entry.bytes.capacity();
        if cap > PLANNER_TAIL_MAX_ENTRY {
            return;
        }
        while self.entries.len() >= PLANNER_TAIL_CAP || self.total_bytes.saturating_add(cap) > PLANNER_TAIL_MAX_BYTES {
            if self.entries.is_empty() {
                break;
            }
            let (_, old) = self.entries.remove(0);
            self.total_bytes = self.total_bytes.saturating_sub(old.bytes.capacity());
        }
        self.total_bytes = self.total_bytes.saturating_add(cap);
        self.entries.push((path, entry));
    }
}

static PLANNER_TAIL_CACHE: OnceLock<Mutex<PlannerTailCache>> = OnceLock::new();

fn planner_tail_cache() -> &'static Mutex<PlannerTailCache> {
    let _ = agy_spawn_cache();
    PLANNER_TAIL_CACHE.get_or_init(Default::default)
}

fn evict_planner_tail(path: &Path) {
    if let Some(c) = PLANNER_TAIL_CACHE.get() {
        c.lock().unwrap_or_else(|e| e.into_inner()).evict(path);
    }
}

/// Compact process-wide LRU of settled finished subagent `tail_walk` verdicts (`!walk.running`), keyed by
/// `(path, FileStamp, tail_bytes, interrupt_marker)`. Replaces 64 KiB raw tail buffers in `PLANNER_TAIL_CACHE`
/// (~150 B/entry vs 64 KiB) so finished subagents neither evict live subagents from `PLANNER_TAIL_CACHE`
/// nor force fresh `Census::default()` callers to re-read dead transcripts cold.
struct SettledWalkEntry {
    stamp: FileStamp,
    tail_bytes: u64,
    interrupt_marker: String,
    waiting: bool,
    tick: u64,
}

#[derive(Default)]
struct SettledWalkCache {
    tick: u64,
    entries: HashMap<PathBuf, SettledWalkEntry>,
}

static PLANNER_SETTLED_WALK: OnceLock<Mutex<SettledWalkCache>> = OnceLock::new();

fn planner_settled_walk() -> &'static Mutex<SettledWalkCache> {
    PLANNER_SETTLED_WALK.get_or_init(Default::default)
}

fn lookup_settled_walk(path: &Path, stamp: FileStamp, tail_bytes: u64, interrupt_marker: &str) -> Option<bool> {
    let mut guard = planner_settled_walk().lock().unwrap_or_else(|e| e.into_inner());
    let matched = guard
        .entries
        .get(path)
        .filter(|e| e.stamp == stamp && e.tail_bytes == tail_bytes && e.interrupt_marker == interrupt_marker)
        .map(|e| e.waiting);
    if let Some(waiting) = matched {
        guard.tick = guard.tick.wrapping_add(1);
        let tick = guard.tick;
        if let Some(e) = guard.entries.get_mut(path) {
            e.tick = tick;
        }
        return Some(waiting);
    }
    None
}

fn record_settled_walk(path: &Path, stamp: FileStamp, tail_bytes: u64, interrupt_marker: &str, waiting: bool) {
    let mut guard = planner_settled_walk().lock().unwrap_or_else(|e| e.into_inner());
    if !guard.entries.contains_key(path) && guard.entries.len() >= MEMO_MAX {
        if let Some(oldest) = guard.entries.iter().min_by_key(|(_, e)| e.tick).map(|(p, _)| p.clone()) {
            guard.entries.remove(&oldest);
        }
    }
    guard.tick = guard.tick.wrapping_add(1);
    let tick = guard.tick;
    guard.entries.insert(
        path.to_path_buf(),
        SettledWalkEntry {
            stamp,
            tail_bytes,
            interrupt_marker: interrupt_marker.to_owned(),
            waiting,
            tick,
        },
    );
}

fn lines_from_tail_slice(slice: &[u8], cut_first: bool) -> Vec<String> {
    let mut lines: Vec<String> = String::from_utf8_lossy(slice).split('\n').map(str::to_owned).collect();
    if cut_first && !lines.is_empty() {
        lines.remove(0);
    }
    lines
}

fn tail(path: &Path, size: u64) -> Option<Vec<String>> {
    if fleetd_infra::transcript::is_packed(path) || fleetd_infra::transcript::partly_packed(path) {
        let (bytes, cut) = fleetd_infra::transcript::tail(path, size).ok()?;
        return Some(lines_from_tail_slice(&bytes, cut));
    }
    let st = match fs::symlink_metadata(path) {
        Ok(m) if m.file_type().is_file() => m,
        _ => {
            evict_planner_tail(path);
            return None;
        }
    };
    let stamp = file_stamp(&st);
    let end = st.len();
    let want = usize::try_from(end.min(size)).ok()?;
    let append_candidate = {
        let mut guard = planner_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pos) = guard.entries.iter().position(|(p, _)| p == path) {
            if guard.entries[pos].1.stamp == stamp && guard.entries[pos].1.bytes.len() >= want {
                let start = guard.entries[pos].1.bytes.len() - want;
                let lines = lines_from_tail_slice(&guard.entries[pos].1.bytes[start..], end > size);
                fleetd_infra::filecache::touch(&mut guard.entries, pos);
                return Some(lines);
            }
            let e = &guard.entries[pos].1;
            let same_inode = e.stamp.dev == stamp.dev && e.stamp.ino == stamp.ino;
            let grew = end > e.stamp.len;
            let delta = end.saturating_sub(e.stamp.len);
            let new_window_start = end.saturating_sub(size);
            if same_inode && grew && delta < size && e.window_start <= new_window_start {
                let (_, entry) = guard.entries.remove(pos);
                guard.total_bytes = guard.total_bytes.saturating_sub(entry.bytes.capacity());
                Some(entry)
            } else {
                let (_, old) = guard.entries.remove(pos);
                guard.total_bytes = guard.total_bytes.saturating_sub(old.bytes.capacity());
                None
            }
        } else {
            None
        }
    };

    let (mut f, fmeta) = match open_regular(path) {
        Ok(v) => v,
        Err(_) => {
            evict_planner_tail(path);
            return None;
        }
    };
    let fend = fmeta.len();
    let fstamp = file_stamp(&fmeta);

    if let Some(mut entry) = append_candidate {
        let probe_len = entry.tail_probe.len();
        let prev_len = entry.stamp.len;
        if fstamp.dev == entry.stamp.dev && fstamp.ino == entry.stamp.ino && fend >= prev_len {
            let delta = fend - prev_len;
            let new_window_start = fend.saturating_sub(size);
            if delta < size && entry.window_start <= new_window_start {
                if let Some(read_start) = prev_len.checked_sub(probe_len as u64) {
                    let total_read = fend - read_start;
                    if let Ok(need) = usize::try_from(total_read) {
                        let mut patch = vec![0u8; need];
                        if f.seek(SeekFrom::Start(read_start)).is_ok()
                            && f.read_exact(&mut patch).is_ok()
                            && &patch[..probe_len] == entry.tail_probe.as_slice()
                        {
                            let appended = &patch[probe_len..];
                            let keep_cap = (entry.bytes.len() as u64)
                                .max(size)
                                .min(PLANNER_TAIL_MAX_ENTRY as u64) as usize;
                            let combined = entry.bytes.len().saturating_add(appended.len());
                            let drop_front = combined.saturating_sub(keep_cap);
                            if drop_front > 0 {
                                let kept = entry.bytes.len().saturating_sub(drop_front);
                                if kept > 0 {
                                    entry.bytes.copy_within(drop_front.., 0);
                                }
                                entry.bytes.truncate(kept);
                            }
                            entry.bytes.extend_from_slice(appended);
                            if entry.bytes.capacity() > entry.bytes.len().saturating_add(4096) {
                                entry.bytes.shrink_to_fit();
                            }
                            let want_now = usize::try_from(fend.min(size)).ok()?;
                            let slice_start = entry.bytes.len().saturating_sub(want_now);
                            let lines = lines_from_tail_slice(&entry.bytes[slice_start..], fend > size);
                            let keep_probe = PLANNER_TAIL_PROBE.min(entry.bytes.len());
                            entry.tail_probe = entry.bytes[entry.bytes.len() - keep_probe..].to_vec();
                            entry.window_start = fend.saturating_sub(entry.bytes.len() as u64);
                            entry.stamp = fstamp;
                            if fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && file_stamp(&m) == fstamp) {
                                planner_tail_cache()
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .put(path.to_path_buf(), entry);
                            }
                            return Some(lines);
                        }
                    }
                }
            }
        }
    }

    // The plain tail window is shared process-wide (`transcript::tail_window`): the lane census's facts or any
    // `transcript::tail` reader may already hold these bytes under a current stamp, so a cold pass reads each file once.
    let (mut buf, fend, fstamp, start) = match fleetd_infra::transcript::tail_window(path, size).ok().flatten() {
        Some((bytes, stamp)) => {
            let fend = stamp.len;
            let start = fend.saturating_sub(bytes.len() as u64);
            (bytes, fend, stamp, start)
        }
        None => {
            let start = fend.saturating_sub(size);
            f.seek(SeekFrom::Start(start)).ok()?;
            let want_now = usize::try_from(fend - start).ok()?;
            let mut buf = Vec::with_capacity(want_now);
            f.read_to_end(&mut buf).ok()?;
            (buf, fend, fstamp, start)
        }
    };
    let lines = lines_from_tail_slice(&buf, fend > size);
    if buf.len() <= PLANNER_TAIL_MAX_ENTRY
        && fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_file() && file_stamp(&m) == fstamp)
    {
        if buf.capacity() > buf.len() {
            buf.shrink_to_fit();
        }
        let keep_probe = PLANNER_TAIL_PROBE.min(buf.len());
        let tail_probe = buf[buf.len() - keep_probe..].to_vec();
        planner_tail_cache().lock().unwrap_or_else(|e| e.into_inner()).put(
            path.to_path_buf(),
            PlannerTailEntry {
                stamp: fstamp,
                window_start: start,
                tail_probe,
                bytes: buf,
            },
        );
    }
    Some(lines)
}

#[derive(Clone)]
struct Walk {
    running: bool,
    newest: Option<String>,
    waiting: bool,
    ended: bool,
    interrupted: bool,
    /// The tool calls of its own that have no result yet, each as the shell text it runs ([`machinewait::texts`]).
    open: Vec<Vec<String>>,
    /// The background shells it started whose end it was not told.
    shells: Vec<String>,
    /// The act of a call that waits for an answer nobody is asked, in one line ([`unanswered`]).
    unanswered: Option<String>,
    /// The permission question the harness says a script of its own stands at.
    asked: Option<Asked>,
    /// Its last act in its own words: the last written sentence of its own tail, else the description of the last call
    /// that carried one (a later call with none does not wipe it). Never the raw command. None when neither stands in
    /// the tail read.
    last_act: Option<String>,
}

/// The harness's word that a script's inner call stands at a permission question: the script's number, the shell text it runs
/// (its act when it runs none; empty when the script is out of the tail read), when the word came and how long the call had
/// waited by then. It holds until another answer or another call than a `Poll` follows.
#[derive(Clone)]
struct Asked {
    eval: String,
    cmd: String,
    at: Option<f64>,
    stood: f64,
}

/// A call as this walk keeps it while it is open or its script may still run: the tool, its act in one line and its shell text.
struct Call {
    tool: String,
    act: String,
    texts: Vec<String>,
}

fn act_of(input: &Value) -> String {
    let words = ["description", "command", "code", "file_path", "url"].iter().find_map(|k| input[*k].as_str().filter(|s| !s.trim().is_empty()));
    words.map(shown).unwrap_or_default()
}

fn shown(text: &str) -> String {
    text.trim().lines().next().unwrap_or_default().chars().take(CMD_SHOWN).collect()
}

/// The act of a child's call that waits for an answer nobody gives: every open call is of a bounded tool and runs none of
/// `subagent_cap.machine_wait_commands` (parallel calls return in one batch, so a sibling wait holds a bounded call's result
/// too).
fn unanswered(open: &BTreeMap<String, Call>, k: &Knobs) -> Option<String> {
    open.values().next()
        .filter(|_| open.values().all(|c| BOUNDED_TOOLS.contains(&c.tool.as_str()) && !machinewait::waits(&c.texts, &k.machine_wait_commands)))
        .map(|c| c.act.clone())
}

/// The permission question `rec`, a child's record, says one of its scripts stands at ([`Asked`]): taken only when the
/// harness itself says the inner call has not started for at least `min_stood_s` seconds, so a brand-new call (`started
/// after 0s`) is never aged across a following `Poll`.
fn asked_in(
    rec: &Value,
    names: &BTreeMap<String, String>,
    scripts: &BTreeMap<String, String>,
    min_stood_s: f64,
) -> Option<Asked> {
    content_blocks(rec.get("message")).into_iter().flatten()
        .filter(|b| b["type"].as_str() == Some("tool_result")
            && b["tool_use_id"].as_str().and_then(|id| names.get(id)).is_some_and(|t| t == "Poll" || crate::codemode::REPL_TOOLS.contains(&t.as_str())))
        .find_map(|b| {
            let text = match &b["content"] {
                Value::String(s) => s.clone(),
                Value::Array(parts) => parts.iter().filter_map(|p| p["text"].as_str()).collect(),
                _ => return None,
            };
            // A quoted event is escaped in its `<`, so only the harness's own tag opens one.
            let (eval, stood) = text.split("<event ").skip(1).filter_map(|e| e.split_once('>'))
                .filter(|(head, _)| head.contains("kind=\"repl-status\""))
                .find_map(|(_, body)| {
                    let mut segs = body.split("</event>").next()?.split(PROMPT_WORDS_TEST).peekable();
                    while let Some(raw) = segs.next() {
                        if segs.peek().is_none() {
                            break;
                        }
                        let before = raw.replace("&#39;", "'");
                        let Some((_, after_hash)) = before.rsplit_once('#') else { continue };
                        let eval: String = after_hash.chars().take_while(char::is_ascii_digit).collect();
                        if eval.is_empty() {
                            continue;
                        }
                        let Some((_, waited)) = before.rsplit_once("started after ") else { continue };
                        let stood = spelled_s(waited);
                        if stood >= min_stood_s {
                            return Some((eval, stood));
                        }
                    }
                    None
                })?;
            let at = rec.get("timestamp").and_then(Value::as_str)
                .and_then(fleetd_infra::time::UtcTimestamp::parse_rfc3339).map(|t| t.as_unix_f64());
            Some(Asked { cmd: scripts.get(&eval).cloned().unwrap_or_default(), eval, at, stood })
        })
}

/// The seconds of the harness's `1h 4m 26s`, read up to its first other word.
fn spelled_s(text: &str) -> f64 {
    text.split_whitespace().map_while(|w| {
        let w = w.trim_end_matches([',', '.', ')', ';']);
        let unit = match w.chars().last()? { 'd' => 86_400.0, 'h' => 3600.0, 'm' => 60.0, 's' => 1.0, _ => return None };
        w[..w.len() - 1].parse::<f64>().ok().filter(|n| n.is_finite() && *n >= 0.0).map(|n| n * unit)
    }).sum()
}

/// Whether a helper's permission-question hint is told to its seat: only when no command of that same helper still runs.
fn asked_told(shells: &[String], live: &BTreeMap<String, Shell>) -> bool {
    !shells.iter().any(|id| live.contains_key(id))
}

fn tail_walk(lines: &[String], k: &Knobs) -> Walk {
    let (mut last, mut newest): (Option<Value>, Option<String>) = (None, None);
    let (mut started, mut done) = (BTreeSet::new(), BTreeSet::new());
    let (mut calls, mut script): (BTreeMap<String, Call>, String) = Default::default();
    let mut asked: Option<Asked> = None;
    // Every call's tool by its id, and what each dispatched script runs by its number.
    let (mut names, mut scripts): (BTreeMap<String, String>, BTreeMap<String, String>) = Default::default();
    // Its last act in its own words: the last written sentence (`last_text`), else the last call's description (`last_desc`).
    let (mut last_text, mut last_desc): (Option<String>, Option<String>) = (None, None);
    for line in lines {
        if let Ok(rec @ Value::Object(_)) = serde_json::from_str::<Value>(line) {
            for block in content_blocks(rec.get("message")).into_iter().flatten() {
                match (block["type"].as_str(), block["id"].as_str(), block["tool_use_id"].as_str()) {
                    (Some("tool_use"), Some(id), _) => {
                        if let Some(code) = block["input"]["code"].as_str() {
                            code.clone_into(&mut script);
                        }
                        let tool = block["name"].as_str().unwrap_or_default().to_owned();
                        if let Some(desc) = block["input"]["description"].as_str().map(shown).filter(|d| !d.is_empty()) {
                            last_desc = Some(desc);
                        }
                        names.insert(id.to_owned(), tool.clone());
                        calls.insert(id.to_owned(), Call { tool, act: act_of(&block["input"]), texts: machinewait::texts(block, &script) });
                    }
                    (Some("tool_result"), _, Some(id)) => {
                        if let Some(call) = calls.remove(id) {
                            if let Some(eval) = block["content"].as_str().and_then(|s| s.strip_prefix("(dispatched #")?.strip_suffix(')')) {
                                scripts.insert(eval.to_owned(), if call.texts.is_empty() { call.act } else { shown(&call.texts.join("; ")) });
                            }
                        }
                    }
                    _ => {}
                }
            }
            let who = rec.get("type").and_then(Value::as_str);
            let polls = || content_blocks(rec.get("message")).into_iter().flatten()
                .all(|b| b["type"].as_str() != Some("tool_use") || b["name"].as_str() == Some("Poll"));
            if who == Some("user") || (who == Some("assistant") && !polls()) {
                asked = asked_in(&rec, &names, &scripts, k.asked_min_stood_s);
            }
            if matches!(who, Some("assistant" | "user")) {
                last = Some(rec.clone());
                if who == Some("assistant") {
                    if let Some(text) = content_blocks(rec.get("message")).into_iter().flatten()
                        .filter(|b| b["type"].as_str() == Some("text"))
                        .filter_map(|b| b["text"].as_str())
                        .map(shown).find(|t| !t.is_empty())
                    {
                        last_text = Some(text);
                    }
                }
            }
            started.extend(background_starts(&rec));
            if let Some(ts) = rec.get("timestamp").and_then(Value::as_str) {
                if newest.as_deref().is_none_or(|n| ts > n) {
                    newest = Some(ts.to_owned());
                }
            }
        }
        if line.contains(NOTE) {
            done.extend(task_ids(line));
        }
    }
    let shells: Vec<String> = started.difference(&done).cloned().collect();
    let parked = !shells.is_empty();
    let unanswered = last.as_ref().and_then(|_| unanswered(&calls, k));
    let open: Vec<Vec<String>> = calls.into_values().map(|c| c.texts).collect();
    let Some(last) = last else {
        return Walk { running: true, newest, waiting: false, ended: false, interrupted: false, open, shells, unanswered, asked, last_act: last_text.or(last_desc) };
    };
    if interrupted(&last, &k.interrupt_marker) {
        return Walk { running: false, newest, waiting: false, ended: false, interrupted: true, open: Vec::new(), shells, unanswered: None, asked: None, last_act: last_text.or(last_desc) };
    }
    let msg = last.get("message");
    let stop = msg.and_then(|m| m.get("stop_reason")).and_then(Value::as_str);
    let has_tool = content_blocks(msg)
        .is_some_and(|b| b.iter().any(|x| x.get("type").and_then(Value::as_str) == Some("tool_use")));
    let ended = last.get("type").and_then(Value::as_str) == Some("assistant")
        && matches!(stop, Some("end_turn" | "stop_sequence"))
        && !thinking_only(msg)
        && !has_tool;
    if parked {
        return Walk { running: true, newest, waiting: ended, ended, interrupted: false, open, shells, unanswered, asked, last_act: last_text.or(last_desc) };
    }
    Walk { running: !ended, newest, waiting: false, ended, interrupted: false, open, shells, unanswered, asked, last_act: last_text.or(last_desc) }
}

/// The description a child was started with, cut to 60 characters (its transcript's own `.meta.json`); empty when none reads.
fn label_of(path: &Path) -> String {
    let meta = path.with_extension("meta.json");
    let doc = fleetd_infra::fs::read_regular(&meta).ok().and_then(|b| fleetd_infra::json::decode::<Value>(&b).ok());
    doc.as_ref().and_then(|d| d["description"].as_str()).unwrap_or_default().trim().chars().take(60).collect()
}

fn helper_group(row: &Value) -> u8 {
    match row["state"].as_str() {
        Some("stands at a permission question") => 0,
        Some(s) if !s.starts_with("waits for") && !s.starts_with("stands at")
            && row["age_s"].as_f64().is_some_and(|age| age > 600.0) => 1,
        _ => 2,
    }
}

fn content_blocks(msg: Option<&Value>) -> Option<&Vec<Value>> {
    msg.and_then(|m| m.get("content")).and_then(Value::as_array)
}

fn interrupted(rec: &Value, mark: &str) -> bool {
    if mark.is_empty() || rec.get("type").and_then(Value::as_str) != Some("user") {
        return false;
    }
    let Some(msg) = rec.get("message").filter(|m| m.is_object()) else { return false };
    match msg.get("content") {
        Some(Value::String(s)) => s.starts_with(mark),
        Some(Value::Array(blocks)) => blocks.iter().any(|b| {
            b.get("type").and_then(Value::as_str) == Some("text")
                && b.get("text").and_then(Value::as_str).unwrap_or_default().starts_with(mark)
        }),
        _ => false,
    }
}

fn thinking_only(msg: Option<&Value>) -> bool {
    content_blocks(msg).is_some_and(|b| {
        !b.is_empty() && b.iter().all(|x| matches!(x.get("type").and_then(Value::as_str), Some("thinking" | "redacted_thinking")))
    })
}

/// Byte cap when reading a child subagent's `.meta.json` completion flag.
const FINISHED_META_MAX_BYTES: u64 = 65_536;

/// The `.meta.json` a transcript's `finished` record lives in — `<stem>.meta.json` beside the plain
/// name of `path` ([`finished_record`], and the shared walk's watch list).
fn finished_meta_path(path: &Path) -> PathBuf {
    let plain = fleetd_infra::transcript::plain_name(path);
    let p = plain.to_string_lossy();
    match p.strip_suffix(".jsonl") {
        Some(stem) => PathBuf::from(format!("{stem}.meta.json")),
        None => PathBuf::from(format!("{p}.meta.json")),
    }
}

fn finished_record(path: &Path, st: Option<&fs::Metadata>) -> bool {
    let meta_path = finished_meta_path(path);
    let Ok(ms) = fs::symlink_metadata(&meta_path) else { return false };
    if !ms.file_type().is_file() {
        return false;
    }
    let own = match st {
        Some(s) => mtime(s),
        None => match fs::symlink_metadata(path).ok().filter(|m| m.file_type().is_file()) {
            Some(s) => mtime(&s),
            None => return false,
        },
    };
    if own > mtime(&ms) + META_SLACK_S {
        return false;
    }
    let Ok(buf) = fleetd_infra::filecache::read_bounded(&meta_path, FINISHED_META_MAX_BYTES) else {
        return false;
    };
    serde_json::from_slice::<Value>(&buf).ok().and_then(|d| d.get("finished").cloned()) == Some(Value::Bool(true))
}

fn harness_started(sess: &Path, proc: &Path) -> Option<f64> {
    live_harnesses(sess, proc)?.into_iter().map(|(_, at)| at).reduce(f64::min)
}

fn live_harnesses(sess: &Path, proc: &Path) -> Option<Vec<(i64, f64)>> {
    live_harnesses_with_ticks(sess, proc).map(|v| v.into_iter().map(|(pid, at, _)| (pid, at)).collect())
}

fn registry_harnesses_with_ticks(sid: &str, proc: &Path, projects: &Path) -> Option<Vec<HarnessEntry>> {
    let reg = projects.parent()?.join("sessions");
    let mut out = Vec::new();
    for entry in fs::read_dir(reg).ok()?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Some(stem) = name.strip_suffix(".json").filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())) else {
            continue;
        };
        let Some(doc) = fleetd_infra::fs::read_regular(&entry.path())
            .ok()
            .and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        else {
            continue;
        };
        if doc.get("sessionId").and_then(Value::as_str) != Some(sid) {
            continue;
        }
        let (Some(pid), Some(started)) = (doc.get("pid").and_then(Value::as_i64), doc.get("startedAt").and_then(Value::as_f64)) else {
            continue;
        };
        let ticks = match doc.get("procStart") {
            Some(Value::Number(n)) if n.is_i64() || n.is_u64() => n.to_string(),
            Some(Value::String(s)) => s.clone(),
            _ => continue,
        };
        if pid.to_string() != stem || doc.get("pid").is_some_and(Value::is_boolean) {
            continue;
        }
        if stat_field(proc, pid, 19).as_deref() == Some(ticks.as_str()) {
            out.push((pid, started / 1000.0, ticks));
        }
    }
    Some(out)
}

fn live_harnesses_with_ticks(sess: &Path, proc: &Path) -> Option<Vec<HarnessEntry>> {
    let projects = sess.parent()?.parent()?;
    if projects.file_name()? != "projects" {
        return None;
    }
    let sid = sess.file_name()?.to_string_lossy().into_owned();
    let out = registry_harnesses_with_ticks(&sid, proc, projects)?;
    if out.is_empty() {
        return harnesses_from_resume_with_ticks(sess, proc, projects);
    }
    Some(out)
}

/// Live harnesses holding `sess` with no registry file in the home its path names: cmdline `--resume <session>` and
/// environ `CLAUDE_CONFIG_DIR` naming a config home whose `projects` folder is this transcript's. Two config homes
/// share one projects folder through a symlink, so the home a transcript path names need not be its harness's. None
/// when the process table does not list.
fn current_effective_uid() -> Option<u32> {
    #[cfg(unix)]
    {
        Some(fleetd_infra::peer::effective_uid())
    }
    #[cfg(not(unix))]
    {
        None
    }
}

fn resumed_sessions(argv: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for (i, word) in argv.iter().enumerate() {
        if let Some(rest) = word.strip_prefix("--resume=") {
            if !rest.is_empty() {
                out.push(rest.to_owned());
            }
        } else if word == "--resume" {
            if let Some(next) = argv.get(i + 1).filter(|s| !s.is_empty()) {
                out.push(next.clone());
            }
        }
    }
    out
}

fn scan_resume_index_with_prev(
    proc: &Path,
    own_uid: Option<u32>,
    prev_envs: &HashMap<(i64, String), PathBuf>,
) -> Option<HashMap<String, Vec<ResumeProc>>> {
    let entries = fs::read_dir(proc).ok()?;
    let btime = btime_of(proc);
    let mut by_sid: HashMap<String, Vec<ResumeProc>> = HashMap::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<i64>() else { continue };
        if pid <= 0 {
            continue;
        }
        if let Some(uid) = own_uid {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.uid() != uid {
                continue;
            }
        }
        let Some(argv) = read_cmdline_for_resume(&entry.path().join("cmdline")) else { continue };
        let sids = resumed_sessions(&argv);
        if sids.is_empty() {
            continue;
        }
        let Some(btime) = btime else { continue };
        let Some(ticks_str) = stat_field(proc, pid, 19) else { continue };
        let Some(ticks) = ticks_str.parse::<f64>().ok() else { continue };
        let config_dir = match prev_envs.get(&(pid, ticks_str.clone())) {
            Some(cached) => cached.clone(),
            None => {
                let Ok(env) = fleetd_infra::fs::read_regular(&entry.path().join("environ")) else { continue };
                let Some(config) = env_value(&env, "CLAUDE_CONFIG_DIR") else { continue };
                PathBuf::from(config)
            }
        };
        let rp = ResumeProc {
            pid,
            started: btime + ticks / 100.0,
            ticks: ticks_str,
            config_dir,
        };
        for sid in sids {
            if by_sid.len() >= MEMO_MAX && !by_sid.contains_key(&sid) {
                continue;
            }
            by_sid.entry(sid).or_default().push(rp.clone());
        }
    }
    Some(by_sid)
}

fn harnesses_from_resume_with_ticks(sess: &Path, proc: &Path, projects: &Path) -> Option<Vec<HarnessEntry>> {
    harnesses_from_resume_with_uid(sess, proc, projects, current_effective_uid())
}

fn harnesses_from_resume_with_uid(
    sess: &Path,
    proc: &Path,
    projects: &Path,
    own_uid: Option<u32>,
) -> Option<Vec<HarnessEntry>> {
    let sid = sess.file_name()?.to_string_lossy().into_owned();
    let entries = fs::read_dir(proc).ok()?;
    // No boot time means no start we can prove. An empty answer, not an unknown one: the table did list.
    let btime = btime_of(proc);
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<i64>() else { continue };
        if pid <= 0 {
            continue;
        }
        if let Some(uid) = own_uid {
            let Ok(meta) = entry.metadata() else { continue };
            if meta.uid() != uid {
                continue;
            }
        }
        let Some(argv) = read_cmdline(&entry.path().join("cmdline")) else { continue };
        if !resumes_session(&argv, &sid) {
            continue;
        }
        let Ok(env) = fleetd_infra::fs::read_regular(&entry.path().join("environ")) else { continue };
        let Some(config) = env_value(&env, "CLAUDE_CONFIG_DIR") else { continue };
        if !same_home(&Path::new(&config).join("projects"), projects) {
            continue;
        }
        let Some(btime) = btime else { continue };
        let Some(ticks_str) = stat_field(proc, pid, 19) else { continue };
        let Some(ticks) = ticks_str.parse::<f64>().ok() else { continue };
        out.push((pid, btime + ticks / 100.0, ticks_str));
    }
    Some(out)
}

fn btime_of(proc: &Path) -> Option<f64> {
    let raw = fleetd_infra::fs::read_regular(&proc.join("stat")).ok()?;
    String::from_utf8_lossy(&raw).lines().find_map(|l| l.strip_prefix("btime ").and_then(|v| v.trim().parse().ok()))
}

fn read_cmdline(path: &Path) -> Option<Vec<String>> {
    let raw = fleetd_infra::fs::read_regular(path).ok()?;
    Some(raw.split(|b| *b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect())
}

/// Read `/proc/<pid>/cmdline` for `--resume` discovery: probes the first 4 KiB first and only reads
/// beyond 4 KiB when `argv[0]` names a Claude/Node harness or the probe already contains `--resume`,
/// avoiding 68 KiB reads of unrelated `ssh` remote-script cmdlines while still parsing long harness argv.
fn read_cmdline_for_resume(path: &Path) -> Option<Vec<String>> {
    // fail-open-allow: procfs /proc/<pid>/cmdline read returns None when a process exits concurrently
    let mut f = fleetd_infra::fs::open_no_follow(path, fs::OpenOptions::new().read(true), true).ok()?;
    if !f.metadata().ok()?.is_file() {
        return None;
    }
    let mut raw = Vec::new();
    let probe_limit = (RESUME_CMDLINE_PROBE_BYTES + 1) as u64;
    (&mut f).take(probe_limit).read_to_end(&mut raw).ok()?;
    if raw.len() > RESUME_CMDLINE_PROBE_BYTES {
        let argv0 = raw.split(|b| *b == 0).next().unwrap_or(&[]);
        let argv0_lower = String::from_utf8_lossy(argv0).to_ascii_lowercase();
        let may_resume = argv0_lower.contains("claude")
            || argv0_lower.contains("node")
            || raw.windows(8).any(|w| w == b"--resume");
        if !may_resume {
            return None;
        }
        let rem = RESUME_CMDLINE_MAX_BYTES.saturating_sub(raw.len() as u64);
        if rem > 0 {
            f.take(rem).read_to_end(&mut raw).ok()?;
        }
    }
    Some(
        raw.split(|b| *b == 0)
            .filter(|w| !w.is_empty())
            .map(|w| String::from_utf8_lossy(w).into_owned())
            .collect(),
    )
}

fn resumes_session(argv: &[String], sid: &str) -> bool {
    argv.iter().enumerate().any(|(i, word)| {
        word.strip_prefix("--resume=").is_some_and(|rest| rest == sid) || (word == "--resume" && argv.get(i + 1).is_some_and(|next| next == sid))
    })
}

fn env_value(raw: &[u8], key: &str) -> Option<String> {
    let prefix = format!("{key}=");
    raw.split(|b| *b == 0).find_map(|field| std::str::from_utf8(field).ok()?.strip_prefix(&prefix).map(str::to_owned))
}

fn same_home(config: &Path, home: &Path) -> bool {
    if config == home {
        return true;
    }
    match (fs::canonicalize(config), fs::canonicalize(home)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

fn descends(mut pid: i64, ancestors: &BTreeSet<i64>, proc: &Path) -> bool {
    for _ in 0..64 {
        if ancestors.contains(&pid) {
            return true;
        }
        match stat_field(proc, pid, 1).and_then(|p| p.parse::<i64>().ok()) {
            Some(parent) if parent > 1 => pid = parent,
            _ => return false,
        }
    }
    false
}

/// Field `n` (0-based) after the command name of `/proc/<pid>/stat`.
fn stat_field(proc: &Path, pid: i64, n: usize) -> Option<String> {
    let raw = fleetd_infra::fs::read_regular(&proc.join(pid.to_string()).join("stat")).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    let after = raw.get(raw.rfind(')')? + 2..)?;
    after.split_whitespace().nth(n).map(str::to_owned)
}

/// The harness transcript directories and the corresponding parent stop-id prefixes.
fn transcript_folders(sess: &Path) -> Result<Vec<(PathBuf, String)>, Unread> {
    let base = sess.join("subagents");
    let mut folders = vec![(base.clone(), String::new())];
    match fs::read_dir(base.join("workflows")) {
        Ok(entries) => {
            for entry in entries {
                let e = entry.map_err(|_| Unread("workflows".into()))?;
                if e.file_type().map_err(|_| Unread("workflows".into()))?.is_dir() {
                    folders.push((e.path(), format!("{}/", e.file_name().to_string_lossy())));
                }
            }
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return Err(Unread("workflows".into())),
    }
    Ok(folders)
}

fn transcripts(sess: &Path, now: f64, deadline: Option<Instant>, k: &Knobs) -> Result<Vec<(String, PathBuf, fs::Metadata)>, Unread> {
    let folders = transcript_folders(sess)?;
    let budget = || deadline.is_some_and(|d| Instant::now() >= d);
    let mut seen: HashSet<(u64, u64)> = HashSet::new();
    let mut out = Vec::new();
    for (folder, prefix) in folders {
        if budget() {
            return Err(Unread("budget".into()));
        }
        let entries = match fs::read_dir(&folder) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return Err(Unread(folder.display().to_string())),
        };
        let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_prefix("agent-").and_then(fleetd_infra::transcript::stem) else { continue };
            let path = entry.path();
            if !fleetd_infra::transcript::is_packed(&path) || !by_id.contains_key(id) {
                by_id.insert(id.to_owned(), path);
            }
        }
        for (id, path) in by_id {
            if budget() {
                return Err(Unread("budget".into()));
            }
            let st = match fs::symlink_metadata(&path) {
                Ok(st) => st,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(_) => return Err(Unread(path.display().to_string())),
            };
            if !st.file_type().is_file() {
                continue;
            }
            if now - mtime(&st) >= k.live_max_age_s {
                continue;
            }
            if !seen.insert((st.dev(), st.ino())) {
                continue;
            }
            out.push((format!("{prefix}{id}"), path, st));
        }
    }
    Ok(out)
}

/// Every agent transcript of the session whatever its age, newest first `(path, mtime, len)`; None when the folder will not list.
fn every_transcript(sess: &Path) -> Option<Vec<(PathBuf, f64, u64)>> {
    let base = sess.join("subagents");
    let mut folders = vec![base.clone()];
    if let Ok(entries) = fs::read_dir(base.join("workflows")) {
        folders.extend(entries.flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()));
    }
    let mut out = Vec::new();
    for folder in folders {
        let entries = match fs::read_dir(&folder) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound && folder == base => return Some(Vec::new()),
            Err(_) => return None,
        };
        let mut by_id: BTreeMap<String, PathBuf> = BTreeMap::new();
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let Some(id) = name.strip_prefix("agent-").and_then(fleetd_infra::transcript::stem) else { continue };
            let path = e.path();
            if !fleetd_infra::transcript::is_packed(&path) || !by_id.contains_key(id) {
                by_id.insert(id.to_owned(), path);
            }
        }
        for (_, path) in by_id {
            // The entry itself, never a link's target: a FIFO, a link (dangling or not) or a directory named like a
            // transcript is not one, and is skipped rather than read or allowed to end the enumeration.
            let m = fs::symlink_metadata(&path).ok()?;
            if !m.file_type().is_file() {
                continue;
            }
            out.push((path, mtime(&m), m.len()));
        }
    }
    out.sort_by(|a, b| b.1.total_cmp(&a.1));
    Some(out)
}

/// One live background shell of a session: its holders and when the earliest started.
#[derive(Clone, Debug, Default)]
pub struct Shell {
    pub pids: Vec<i64>,
    pub started: Option<f64>,
    /// The task's output file: when it was last written is when the task last printed.
    pub output: PathBuf,
}

/// {session id: {shell id: Shell}}: the process table's task-output holders by session.
type Holders = BTreeMap<String, BTreeMap<String, Shell>>;

/// The newest pass over /proc, for every census of this process, and what it learned of each command line. The
/// front holds four censuses (the spawn door's and the slots writer's, a rest's, a relaunch's, the team page's);
/// each took its own pass. The lock is held through a pass, so readers that find it past the window together wait
/// for one.
fn shared_holders(window_s: f64) -> std::io::Result<(Instant, Arc<Holders>)> {
    #[derive(Default)]
    struct Shared {
        last: Option<(Instant, Arc<Holders>)>,
        told: HashMap<i64, Told>,
    }
    static SHARED: OnceLock<Mutex<Shared>> = OnceLock::new();
    let mut shared = SHARED.get_or_init(Mutex::default).lock().unwrap_or_else(|p| p.into_inner());
    if let Some((at, all)) = shared.last.as_ref().filter(|(at, _)| at.elapsed().as_secs_f64() < window_s) {
        return Ok((*at, Arc::clone(all)));
    }
    let at = Instant::now();
    let all = Arc::new(held_shell_snapshot(Path::new("/proc"), &mut shared.told)?);
    shared.last = Some((at, Arc::clone(&all)));
    Ok((at, all))
}

/// What one process image is: its start ticks, its name, and where its argv sits. A reused pid moves the first and an
/// exec the last, so a command line read under one of these is that image's for good.
type Image = (String, String, String, String);

/// What the holders pass asks of a command line, kept for the image it was read from.
struct Told {
    image: Image,
    sleeps: bool,
    wraps: bool,
}

/// The fields of one `/proc/<pid>/stat` line a holders pass reads.
struct Line {
    parent: Option<i64>,
    started: Option<f64>,
    /// None where the line does not say where the argv sits: that command line is read at every pass.
    image: Option<Image>,
}

/// One pass's readings: each process's stat line at most once, and a command line only for an image not met before.
struct Pass<'a> {
    proc: &'a Path,
    lines: HashMap<i64, Line>,
    told: &'a mut HashMap<i64, Told>,
}

impl<'a> Pass<'a> {
    fn new(proc: &'a Path, told: &'a mut HashMap<i64, Told>) -> Self {
        Pass { proc, lines: HashMap::new(), told }
    }

    fn line(&mut self, pid: i64) -> &Line {
        let proc = self.proc;
        self.lines.entry(pid).or_insert_with(|| {
            let raw = fleetd_infra::fs::read_regular(&proc.join(pid.to_string()).join("stat")).unwrap_or_default();
            let raw = String::from_utf8_lossy(&raw);
            let name = raw.find('(').zip(raw.rfind(')')).and_then(|(a, b)| raw.get(a + 1..b)).unwrap_or_default();
            let rest: Vec<&str> = raw.rfind(')').and_then(|end| raw.get(end + 1..)).unwrap_or_default().split_whitespace().collect();
            let field = |n: usize| rest.get(n).copied();
            Line {
                parent: field(1).and_then(|v| v.parse().ok()),
                started: field(19).and_then(|v| v.parse().ok()),
                // proc(5) fields 22, 48 and 49; the kernel writes 0 for an argv this reader may not see.
                image: field(19).zip(field(45).filter(|a| *a != "0").zip(field(46))).map(|(born, (from, to))| {
                    (born.to_owned(), name.to_owned(), from.to_owned(), to.to_owned())
                }),
            }
        })
    }

    /// (is it a `sleep`, is it a harness's shell wrapper); neither when its command line does not read.
    fn told(&mut self, pid: i64) -> (bool, bool) {
        let image = self.line(pid).image.clone();
        if let Some(kept) = self.told.get(&pid).filter(|kept| Some(&kept.image) == image.as_ref()) {
            return (kept.sleeps, kept.wraps);
        }
        let Some(argv) = cmdline(self.proc, pid) else { return (false, false) };
        let (sleeps, wraps) = (argv.split(|&b| b == 0).next() == Some(b"sleep"), argv.windows(WRAPPER_MARK.len()).any(|w| w == WRAPPER_MARK));
        if let Some(image) = image {
            self.told.insert(pid, Told { image, sleeps, wraps });
        }
        (sleeps, wraps)
    }

    /// Whether holder `pid` is only waiting: a wrapper's `sleep`, or a wrapper whose every child sleeps.
    fn idle(&mut self, pid: i64) -> Option<bool> {
        let (sleeps, wraps) = self.told(pid);
        if sleeps {
            let parent = self.line(pid).parent?;
            return Some(self.told(parent).1);
        }
        if wraps {
            let kids = fleetd_infra::fs::read_regular(
                &self.proc.join(pid.to_string()).join("task").join(pid.to_string()).join("children"),
            )
            .ok()?;
            let kids = String::from_utf8(kids).ok()?;
            let kids: Option<Vec<i64>> = kids.split_whitespace().map(|k| k.parse().ok()).collect();
            return Some(kids?.into_iter().all(|k| self.told(k).0));
        }
        Some(false)
    }

    /// Forget every process this pass did not meet, so what is kept is no more than one pass's processes.
    fn end(self) {
        let lines = self.lines;
        self.told.retain(|pid, _| lines.contains_key(pid));
    }
}

fn held_shell_snapshot(proc: &Path, told: &mut HashMap<i64, Told>) -> std::io::Result<Holders> {
    let uid = fleetd_infra::peer::effective_uid();
    let boot = btime_of(proc);
    let hz = clock_ticks();
    let mut holders = Vec::new();
    for entry in fs::read_dir(proc)?.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        let Ok(pid) = name.parse::<i64>() else { continue };
        if !fs::metadata(entry.path()).is_ok_and(|m| m.uid() == uid) {
            continue;
        }
        let mut seen = BTreeSet::new();
        for fd in ["1", "2"] {
            let Ok(target) = fs::read_link(entry.path().join("fd").join(fd)) else { continue };
            if let Some(got) = task_output(&target) {
                if seen.insert(got.clone()) {
                    holders.push((pid, got.0, got.1, target));
                }
            }
        }
    }
    let mut out: BTreeMap<String, BTreeMap<String, Shell>> = BTreeMap::new();
    let mut pass = Pass::new(proc, told);
    for (pid, session, shell, output) in holders {
        if pass.idle(pid) == Some(true) {
            continue;
        }
        let got = out.entry(session).or_default().entry(shell).or_default();
        got.pids.push(pid);
        got.output = output;
        let at = match (boot, hz) {
            (Some(b), Some(hz)) => pass.line(pid).started.map(|t| b + t / hz),
            _ => None,
        };
        if let Some(at) = at {
            if got.started.is_none_or(|s| at < s) {
                got.started = Some(at);
            }
        }
    }
    pass.end();
    Ok(out)
}

/// `.../<session>/tasks/<shell>.output` -> (session, shell).
fn task_output(target: &Path) -> Option<(String, String)> {
    let name = target.file_name()?.to_str()?;
    let shell = name.strip_suffix(".output").filter(|s| is_shell_id(s))?;
    let tasks = target.parent()?;
    if tasks.file_name()? != "tasks" {
        return None;
    }
    let session = tasks.parent()?.file_name()?.to_str()?.to_owned();
    (!session.is_empty()).then(|| (session, shell.to_owned()))
}

/// The kernel's clock ticks per second, from this process's auxiliary vector (AT_CLKTCK).
pub(crate) fn clock_ticks() -> Option<f64> {
    const AT_CLKTCK: u64 = 17;
    let raw = fleetd_infra::fs::read_regular(Path::new("/proc/self/auxv")).ok()?;
    raw.as_chunks::<16>().0.iter().find_map(|pair| {
        let key = u64::from_ne_bytes(pair[..8].try_into().ok()?);
        let val = u64::from_ne_bytes(pair[8..].try_into().ok()?);
        (key == AT_CLKTCK && val > 0).then_some(val as f64)
    })
}

fn cmdline(proc: &Path, pid: i64) -> Option<Vec<u8>> {
    fleetd_infra::fs::read_head(&proc.join(pid.to_string()).join("cmdline"), 8192).ok()
}

/// The words a harness's shell wrapper carries in its command line.
const WRAPPER_MARK: &[u8] = b"shell-snapshots/snapshot-bash-";

fn is_wrapper(pid: i64, proc: &Path) -> bool {
    cmdline(proc, pid).is_some_and(|c| c.windows(WRAPPER_MARK.len()).any(|w| w == WRAPPER_MARK))
}

fn argv_of(proc: &Path, pid: i64) -> Vec<String> {
    let words = cmdline(proc, pid).unwrap_or_default();
    words.split(|&b| b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect()
}

/// Whether `pid` runs one of `waits`, by its own words or past an interpreter's (`python3 wait.py`).
fn waits_for_another(pid: i64, proc: &Path, waits: &[String]) -> bool {
    let argv = argv_of(proc, pid);
    (0..argv.len().min(ARGV_STARTS)).any(|at| machinewait::waits(&[argv[at..].join(" ")], waits))
}

/// `pids` and the processes under them: a wait whose output is piped or discarded holds no task file, its shell does.
fn with_children(pids: &[i64], proc: &Path) -> Vec<i64> {
    let mut all = pids.to_vec();
    let mut at = 0;
    while at < all.len() && all.len() < TREE_MAX {
        let pid = all[at].to_string();
        let kids = fleetd_infra::fs::read_regular(&proc.join(&pid).join("task").join(&pid).join("children")).unwrap_or_default();
        for kid in String::from_utf8_lossy(&kids).split_whitespace().filter_map(|w| w.parse().ok()) {
            if !all.contains(&kid) {
                all.push(kid);
            }
        }
        at += 1;
    }
    all
}

/// The command a task runs: the first of its processes that is not the harness's wrapper, cut to 60 characters.
fn command_of(pids: &[i64], proc: &Path) -> String {
    let argv = pids.iter().filter(|p| !is_wrapper(**p, proc)).map(|p| argv_of(proc, *p)).find(|a| !a.is_empty()).unwrap_or_default();
    argv.join(" ").chars().filter(|c| !c.is_control() && *c != '`').take(CMD_SHOWN).collect()
}


/// `os.path.normpath` of a POSIX path.
pub(crate) fn normpath(path: &str) -> String {
    let abs = path.starts_with('/');
    let mut out: Vec<&str> = Vec::new();
    for part in path.split('/').filter(|p| !p.is_empty() && *p != ".") {
        if part == ".." && out.last().is_some_and(|l| *l != "..") {
            out.pop();
        } else if part != ".." || !abs {
            out.push(part);
        }
    }
    let body = out.join("/");
    match (abs, body.is_empty()) {
        (true, _) => format!("/{body}"),
        (false, true) => ".".into(),
        (false, false) => body,
    }
}

/// The agy conversation transcript `path` names: duty 8's one spelling rule, which the hook adapters read too.
pub use fleetd_tasks::lane_census::agy_transcript_of;

/// True when `path` names an agy conversation transcript (`agy_transcript_of`).
pub(crate) fn is_agy_transcript(path: &str) -> bool {
    agy_transcript_of(path).is_some()
}

/// The transcript of the conversation agy's own store file `<root>/conversations/<id>.{db,pb}` holds:
/// `<root>/brain/<id>/.system_generated/logs/transcript.jsonl`, whether or not it is there (a missing one reads UNKNOWN).
fn agy_conversations_sibling(path: &str) -> Option<String> {
    let store = PathBuf::from(normpath(path));
    let id = store.file_name()?.to_str()?;
    let id = id.strip_suffix(".db").or_else(|| id.strip_suffix(".pb"))?;
    let folder = store.parent().filter(|d| d.file_name().is_some_and(|n| n == "conversations"))?;
    agy_transcript_of(&agy_transcript(&folder.parent()?.join("brain"), id).to_string_lossy())
}

/// Where a session's helpers are recorded.
enum Layout {
    /// An agy conversation, by its transcript.
    Agy(String),
    /// The session directory a Claude-shaped harness keeps its `subagents/` tree in.
    Claude(PathBuf),
}

/// The layout the session `payload` names, or (reader, what, how) naming why this census cannot read its helpers. Every
/// count and every verdict asks it first: walked as a Claude session, a layout this census does not know has no
/// `subagents/` folder and counts a false 0.
fn layout(payload: &Value) -> Result<Layout, (&'static str, &'static str, String)> {
    let tpath = payload.get("transcript_path").and_then(Value::as_str);
    if let Some(agy) = tpath.and_then(|p| agy_transcript_of(p).or_else(|| agy_conversations_sibling(p))) {
        return Ok(Layout::Agy(agy));
    }
    let Some(sess) = session_dir(payload) else {
        return Err(("parent-transcript", "the parent transcript", "not bound: the call names no transcript_path".into()));
    };
    match tpath.and_then(unread_harness) {
        Some(foreign) => Err(("harness", "the harness layout", foreign.into())),
        None => Ok(Layout::Claude(sess)),
    }
}

pub(crate) fn agy_conversation_id(path: &str) -> Option<String> {
    agy_transcript_of(path).map(|t| t.rsplit('/').nth(3).unwrap_or_default().to_owned())
}

fn up(path: &str, n: usize) -> PathBuf {
    let mut p = PathBuf::from(normpath(path));
    for _ in 0..n {
        p.pop();
    }
    p
}

/// How deep the census follows agy conversations that spawn their own: a child's children, and theirs, to this depth.
const AGY_NEST_MAX: usize = 4;

fn agy_transcript(brain: &Path, cid: &str) -> PathBuf {
    brain.join(cid).join(".system_generated/logs/transcript.jsonl")
}

fn ident(s: &str) -> usize {
    s.bytes().take_while(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-')).count()
}

fn spawn_ids(content: &str) -> Vec<String> {
    const HEAD: &str = "Created the following subagent:";
    let (mut out, mut from) = (Vec::new(), 0);
    while let Some(at) = content[from..].find(HEAD).map(|i| from + i) {
        from = at + 1;
        let rest = content[at + HEAD.len()..].trim_start();
        let Some(body) = rest.strip_prefix('{') else { continue };
        let window: String = body.chars().take_while(|c| *c != '}').take(4001).collect();
        let window = &window[..window.char_indices().nth(4000).map_or(window.len(), |(i, _)| i)];
        let found = window.match_indices("\"conversationId\"").find_map(|(i, key)| {
            let tail = body[i + key.len()..].trim_start().strip_prefix(':')?.trim_start().strip_prefix('"')?;
            let n = ident(tail);
            (n > 0 && tail[n..].starts_with('"')).then(|| (tail[..n].to_owned(), body.len() - tail.len() + n + 1))
        });
        if let Some((cid, end)) = found {
            out.push(cid);
            from = content.len() - body.len() + end;
        }
    }
    out
}

fn sender_of(content: &str) -> Option<String> {
    content.match_indices("[Message]").find_map(|(at, m)| {
        let line = content[at + m.len()..].split('\n').next().unwrap_or_default();
        line.match_indices("sender=").find_map(|(i, s)| {
            let word = line[..i].chars().next_back().is_some_and(|c| c.is_alphanumeric() || c == '_');
            let n = ident(&line[i + s.len()..]);
            (!word && n > 0).then(|| line[i + s.len()..i + s.len() + n].to_owned())
        })
    })
}

/// Bounded stat-keyed / incremental caches for Antigravity parent & spawn transcript reads.
const AGY_CACHE_CAP: usize = 256;
const AGY_PROOF_BYTES: usize = 64;
const AGY_RACY_NS: i64 = 2_000_000_000;
/// read_agy_head_candidates' scan bounds: at most this many non-empty head segments are examined for sender=
/// records, and the head read itself stops at this many bytes — a bounded look at a transcript's head, whose
/// candidates past either bound belong to the message cache's deeper read, not this one.
const AGY_HEAD_SEGMENTS: usize = 6;
const AGY_HEAD_BYTES: u64 = 65536;

fn stamp_settled(st: &fs::Metadata) -> bool {
    let mtime_ns = st.mtime().saturating_mul(1_000_000_000).saturating_add(st.mtime_nsec());
    let ctime_ns = st.ctime().saturating_mul(1_000_000_000).saturating_add(st.ctime_nsec());
    let now_ns = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_nanos()).ok());
    now_ns.is_some_and(|now| i128::from(now) - i128::from(mtime_ns.max(ctime_ns)) > i128::from(AGY_RACY_NS))
}

struct AgySpawnEntry {
    tick: u64,
    dev: u64,
    ino: u64,
    cursor: u64,
    stamp: FileStamp,
    proof: Vec<u8>,
    ledger: AgyLedger,
}

impl AgySpawnEntry {
    fn approx_bytes(&self) -> u64 {
        let ids_b: u64 = self.ledger.ids.iter().map(|s| s.capacity() as u64 + 24).sum();
        128 + self.proof.capacity() as u64 + ids_b + 8 * self.ledger.open.capacity() as u64
    }
}

/// What an agy transcript has said so far: the conversations it spawned, in order, and the background tasks of its own
/// (agy's `<conversation>/task-<n>`: a command it left running, a timer) that started and have not ended.
#[derive(Clone, Default)]
struct AgyLedger {
    ids: Vec<String>,
    open: Vec<u64>,
}

/// The task number of `<me>/task-<n>` at the start of `at`, and the text after it.
fn agy_task_at<'a>(at: &'a str, me: &str) -> Option<(u64, &'a str)> {
    let rest = at.strip_prefix(me)?.strip_prefix("/task-")?;
    let n = rest.bytes().take_while(u8::is_ascii_digit).count();
    Some((rest[..n].parse().ok()?, &rest[n..]))
}

impl AgyLedger {
    /// Reads `buf` to its last whole line; returns the bytes read. `me` is the transcript's own conversation id.
    fn read(&mut self, buf: &[u8], me: &str) -> usize {
        let cut = buf.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
        for line in buf[..cut].split(|b| *b == b'\n') {
            // A record is JSON, so one that is not UTF-8 would not parse below either.
            let Ok(text) = std::str::from_utf8(line) else { continue };
            let spawn = text.contains("Created the following subagent:");
            let task = !me.is_empty() && text.contains("/task-");
            if !spawn && !task {
                continue;
            }
            let Ok(rec) = serde_json::from_slice::<Value>(line) else { continue };
            let Some(content) = rec.get("content").and_then(Value::as_str) else { continue };
            if let Some(content) = fleetd_tasks::lane_census::agy_spawn_text(&rec).filter(|_| spawn) {
                for cid in spawn_ids(content) {
                    if !self.ids.contains(&cid) {
                        self.ids.push(cid);
                    }
                }
            }
            if task {
                self.task_record(rec["type"].as_str().unwrap_or_default(), rec["status"].as_str().unwrap_or_default(), content, me);
            }
        }
        cut
    }

    /// One record's word on this conversation's own background tasks. A RUNNING step "running as a background task with
    /// task id: <me>/task-<n>" opens one. It ends when a message from it is delivered (its result, its cancel, a timer's
    /// prompt; never the "still running" notice), a kill answers `Task "<me>/task-<n>" cancelled.`, or a status check reads
    /// other than RUNNING.
    fn task_record(&mut self, kind: &str, status: &str, content: &str, me: &str) {
        let at = |pat: &'static str| content.match_indices(pat).filter_map(move |(i, p)| agy_task_at(&content[i + p.len()..], me));
        if kind == "GENERIC" && status == "RUNNING" {
            for (n, _) in at("running as a background task with task id: ") {
                if !self.open.contains(&n) {
                    self.open.push(n);
                }
            }
        }
        let mut ended = Vec::new();
        if kind == "SYSTEM_MESSAGE" {
            for (n, rest) in at("sender=") {
                let line = rest.split('\n').next().unwrap_or_default();
                if line.find(" content=").is_some_and(|c| !line[c + 9..].starts_with("Background command is still running")) {
                    ended.push(n);
                }
            }
        }
        if kind == "GENERIC" {
            ended.extend(at("Task \"").filter(|(_, rest)| rest.starts_with("\" cancelled")).map(|(n, _)| n));
            ended.extend(at("Task: ").filter(|(_, rest)| rest.strip_prefix("\nStatus: ").is_some_and(|s| !s.starts_with("RUNNING"))).map(|(n, _)| n));
        }
        self.open.retain(|n| !ended.contains(n));
    }
}

/// The conversation id an agy transcript path `<brain>/<id>/.system_generated/logs/transcript.jsonl` belongs to.
fn agy_me(path: &Path) -> String {
    path.ancestors().nth(3).and_then(Path::file_name).map(|s| s.to_string_lossy().into_owned()).unwrap_or_default()
}

#[derive(Default)]
struct AgySpawnCache {
    tick: u64,
    entries: HashMap<PathBuf, AgySpawnEntry>,
}

impl AgySpawnCache {
    fn upsert(&mut self, path: PathBuf, mut entry: AgySpawnEntry) {
        if !self.entries.contains_key(&path) && self.entries.len() >= AGY_CACHE_CAP {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        self.entries.insert(path, entry);
    }
}

struct AgyHeadEntry {
    tick: u64,
    dev: u64,
    ino: u64,
    head_len: u64,
    stamp: FileStamp,
    proof: Vec<u8>,
    complete: bool,
    candidates: Vec<String>,
}

impl AgyHeadEntry {
    fn approx_bytes(&self) -> u64 {
        let c_b: u64 = self.candidates.iter().map(|s| s.capacity() as u64 + 24).sum();
        128 + self.proof.capacity() as u64 + c_b
    }
}

#[derive(Default)]
struct AgyHeadCache {
    tick: u64,
    entries: HashMap<PathBuf, AgyHeadEntry>,
}

impl AgyHeadCache {
    fn upsert(&mut self, path: PathBuf, mut entry: AgyHeadEntry) {
        if !self.entries.contains_key(&path) && self.entries.len() >= AGY_CACHE_CAP {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, e)| e.tick).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        entry.tick = self.tick;
        self.entries.insert(path, entry);
    }
}

#[derive(Default)]
struct AgyMsgCache {
    tick: u64,
    entries: HashMap<PathBuf, (u64, FileStamp, Vec<String>)>,
}

impl AgyMsgCache {
    fn upsert(&mut self, path: PathBuf, stamp: FileStamp, senders: Vec<String>) {
        if !self.entries.contains_key(&path) && self.entries.len() >= AGY_CACHE_CAP {
            if let Some(oldest) = self.entries.iter().min_by_key(|(_, (t, _, _))| *t).map(|(k, _)| k.clone()) {
                self.entries.remove(&oldest);
            }
        }
        self.tick = self.tick.wrapping_add(1);
        let tick = self.tick;
        self.entries.insert(path, (tick, stamp, senders));
    }
}

static AGY_SPAWN_CACHE: OnceLock<Mutex<AgySpawnCache>> = OnceLock::new();
static AGY_HEAD_CACHE: OnceLock<Mutex<AgyHeadCache>> = OnceLock::new();
static AGY_MSG_CACHE: OnceLock<Mutex<AgyMsgCache>> = OnceLock::new();

fn agy_spawn_cache() -> &'static Mutex<AgySpawnCache> {
    AGY_SPAWN_CACHE.get_or_init(|| {
        fleetd_infra::heap::register(|| Some(agy_caches_census()));
        Mutex::new(AgySpawnCache::default())
    })
}

fn agy_head_cache() -> &'static Mutex<AgyHeadCache> {
    let _ = agy_spawn_cache();
    AGY_HEAD_CACHE.get_or_init(|| Mutex::new(AgyHeadCache::default()))
}

fn agy_msg_cache() -> &'static Mutex<AgyMsgCache> {
    let _ = agy_spawn_cache();
    AGY_MSG_CACHE.get_or_init(|| Mutex::new(AgyMsgCache::default()))
}

/// Heap-census readings for the bounded Antigravity transcript caches (reported via `fleetd_infra::heap::registered`).
pub fn agy_caches_census() -> Vec<fleetd_infra::heap::Reading> {
    use fleetd_infra::heap::Reading;
    let mut out = Vec::with_capacity(3);
    let spawns = Reading::new("planner.census.agy_spawns", "census.rs:AGY_SPAWN_CACHE", "agy parent spawn cursors")
        .bound(AGY_CACHE_CAP);
    out.push(match AGY_SPAWN_CACHE.get() {
        Some(c) => spawns.read(c, |r, held| {
            let bytes: u64 = held.entries.iter().map(|(p, e)| p.as_os_str().len() as u64 + e.approx_bytes()).sum();
            r.entries(held.entries.len()).bytes(bytes).estimate()
        }),
        None => spawns.entries(0).bytes(0),
    });
    let heads = Reading::new("planner.census.agy_head_senders", "census.rs:AGY_HEAD_CACHE", "agy head sender caches")
        .bound(AGY_CACHE_CAP);
    out.push(match AGY_HEAD_CACHE.get() {
        Some(c) => heads.read(c, |r, held| {
            let bytes: u64 = held.entries.iter().map(|(p, e)| p.as_os_str().len() as u64 + e.approx_bytes()).sum();
            r.entries(held.entries.len()).bytes(bytes).estimate()
        }),
        None => heads.entries(0).bytes(0),
    });
    let msgs = Reading::new("planner.census.agy_msg_senders", "census.rs:AGY_MSG_CACHE", "agy messages dir sender caches")
        .bound(AGY_CACHE_CAP);
    out.push(match AGY_MSG_CACHE.get() {
        Some(c) => msgs.read(c, |r, held| {
            let bytes: u64 = held
                .entries
                .iter()
                .map(|(p, (_, _, s))| {
                    p.as_os_str().len() as u64 + 96 + s.iter().map(|x| x.capacity() as u64 + 24).sum::<u64>()
                })
                .sum();
            r.entries(held.entries.len()).bytes(bytes).estimate()
        }),
        None => msgs.entries(0).bytes(0),
    });
    let tails = Reading::new(
        "planner.census.claude_tails",
        "census.rs:PLANNER_TAIL_CACHE",
        "PLANNER_TAIL_CAP (1024) incremental sliding-window child transcript tails",
    )
    .bound(PLANNER_TAIL_CAP)
    .bound_bytes(PLANNER_TAIL_MAX_BYTES as u64);
    out.push(match PLANNER_TAIL_CACHE.get() {
        Some(c) => tails.read(c, |r, held| {
            let meta: u64 = held.entries.iter().map(|(p, _)| p.as_os_str().len() as u64 + 160).sum();
            r.entries(held.entries.len()).bytes((held.total_bytes as u64).saturating_add(meta))
        }),
        None => tails.entries(0).bytes(0),
    });
    let settled = Reading::new(
        "planner.census.settled_walks",
        "census.rs:PLANNER_SETTLED_WALK",
        "MEMO_MAX (4096) compact settled finished subagent walk verdicts",
    )
    .bound(MEMO_MAX);
    out.push(match PLANNER_SETTLED_WALK.get() {
        Some(c) => settled.read(c, |r, held| {
            let bytes: u64 = held
                .entries
                .iter()
                .map(|(p, e)| p.as_os_str().len() as u64 + e.interrupt_marker.capacity() as u64 + 128)
                .sum();
            r.entries(held.entries.len()).bytes(bytes).estimate()
        }),
        None => settled.entries(0).bytes(0),
    });
    out
}

fn tail_proof(slice: &[u8]) -> Vec<u8> {
    let n = slice.len().min(AGY_PROOF_BYTES);
    slice[slice.len() - n..].to_vec()
}

/// How much of an agy transcript one step reads. What a step read is kept, so a parent too big for one count's
/// budget is read to its end over the next ones instead of from its start each time.
const AGY_STEP_BYTES: u64 = 8 << 20;

/// Incremental ledger shared by `agy_has_child`, `Census::agy_ids` and `agy_is_running`: reads 0 bytes on settled unchanged
/// transcripts, 64-byte proof on active unchanged >4 KiB ones, and O(delta) on append-only growth. A read past `deadline` is
/// "budget", and the next one goes on from where it stopped.
fn agy_ledger_cached(parent: &Path, deadline: Option<Instant>) -> Result<AgyLedger, Unread> {
    let unread = || Unread(parent.to_string_lossy().into_owned());
    let st = match fs::symlink_metadata(parent) {
        Ok(st) if st.file_type().is_file() => st,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            if let Ok(mut c) = agy_spawn_cache().lock() {
                c.entries.remove(parent);
            }
            return Ok(AgyLedger::default());
        }
        _ => {
            if let Ok(mut c) = agy_spawn_cache().lock() {
                c.entries.remove(parent);
            }
            return Err(unread());
        }
    };
    let stamp = file_stamp(&st);
    let settled = stamp_settled(&st);
    let len = st.len();
    let held = agy_spawn_cache().lock().ok().and_then(|mut c| {
        let matched = c.entries.get(parent).is_some_and(|e| e.dev == st.dev() && e.ino == st.ino());
        if !matched {
            return None;
        }
        c.tick = c.tick.wrapping_add(1);
        let tick = c.tick;
        let e = c.entries.get_mut(parent)?;
        e.tick = tick;
        Some((e.cursor, e.stamp, e.proof.clone(), e.ledger.clone()))
    });

    let (mut cursor, mut proof, mut ledger) = (0u64, Vec::new(), AgyLedger::default());
    if let Some((held_cursor, cached_stamp, held_proof, held_ledger)) = held {
        if len == held_cursor && cached_stamp == stamp && settled {
            return Ok(held_ledger);
        }
        let proven = !held_proof.is_empty() && held_cursor >= held_proof.len() as u64 && {
            let mut check = vec![0u8; held_proof.len()];
            open_regular(parent).is_ok_and(|(mut f, _)| {
                f.seek(SeekFrom::Start(held_cursor - held_proof.len() as u64)).is_ok() && f.read_exact(&mut check).is_ok()
            }) && check == held_proof
        };
        if proven && len == held_cursor && len > 4096 {
            return Ok(held_ledger);
        }
        if proven && len > held_cursor {
            (cursor, proof, ledger) = (held_cursor, held_proof, held_ledger);
        }
    }

    let (mut f, _) = open_regular(parent).map_err(|_| unread())?;
    f.seek(SeekFrom::Start(cursor)).map_err(|_| unread())?;
    let (me, mut buf) = (agy_me(parent), Vec::new());
    loop {
        let got = (&mut f).take(AGY_STEP_BYTES).read_to_end(&mut buf).map_err(|_| unread())?;
        let cut = ledger.read(&buf, &me);
        if cut > 0 {
            cursor += cut as u64;
            proof = tail_proof(&buf[..cut]);
            buf.drain(..cut);
        }
        if let Ok(mut c) = agy_spawn_cache().lock() {
            c.upsert(
                parent.to_path_buf(),
                AgySpawnEntry { tick: 0, dev: st.dev(), ino: st.ino(), cursor, stamp, proof: proof.clone(), ledger: ledger.clone() },
            );
        }
        if (got as u64) < AGY_STEP_BYTES {
            return Ok(ledger);
        }
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return Err(Unread("budget".into()));
        }
    }
}

pub fn agy_has_child(parent: &str, cid: &str) -> bool {
    let Some(parent) = agy_transcript_of(parent) else {
        return false;
    };
    if cid.is_empty() {
        return false;
    }
    up(&parent, 3).join(".system_generated/subagents").join(format!("{cid}.json")).is_file()
        || agy_ledger_cached(Path::new(&parent), None).is_ok_and(|l| l.ids.iter().any(|i| i == cid))
}

fn read_head(path: &Path, max: u64) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    let (f, _) = open_regular(path).ok()?;
    f.take(max).read_to_end(&mut buf).ok()?;
    Some(buf)
}

/// Read up to `max_lines` non-empty lines from the start of `path`, bounded by `max_bytes`, returning
/// `(candidates, bytes_read, first_64_proof, saw_all_lines)`.
fn read_agy_head_candidates(path: &Path, cid: &str) -> (Vec<String>, u64, Vec<u8>, bool) {
    let Ok((f, _)) = open_regular(path) else {
        return (Vec::new(), 0, Vec::new(), false);
    };
    let mut rdr = BufReader::with_capacity(4096, f.take(AGY_HEAD_BYTES));
    let mut line_buf = Vec::new();
    let mut total_read = 0u64;
    let mut proof = Vec::with_capacity(AGY_PROOF_BYTES);
    let mut non_empty = 0usize;
    let mut candidates = Vec::new();
    while non_empty < AGY_HEAD_SEGMENTS {
        line_buf.clear();
        let Ok(n) = rdr.read_until(b'\n', &mut line_buf) else { break };
        if n == 0 {
            break;
        }
        if proof.len() < AGY_PROOF_BYTES {
            let take = (AGY_PROOF_BYTES - proof.len()).min(line_buf.len());
            proof.extend_from_slice(&line_buf[..take]);
        }
        total_read = total_read.saturating_add(n as u64);
        for seg in line_buf.split(|b| *b == b'\n' || *b == b'\r').filter(|l| !l.is_empty()) {
            non_empty += 1;
            if seg.windows(7).any(|w| w == b"sender=") {
                let rec: Option<Value> = serde_json::from_slice(seg).ok();
                if let Some(sender) = rec.as_ref().and_then(|r| r.get("content")?.as_str()).and_then(sender_of) {
                    if sender != cid && !candidates.contains(&sender) {
                        candidates.push(sender);
                    }
                }
            }
            if non_empty >= AGY_HEAD_SEGMENTS {
                break;
            }
        }
    }
    let complete = non_empty >= AGY_HEAD_SEGMENTS || total_read >= AGY_HEAD_BYTES;
    (candidates, total_read, proof, complete)
}

fn agy_head_candidates_cached(path: &Path, cid: &str) -> Vec<String> {
    let Ok(st) = fs::symlink_metadata(path) else {
        if let Ok(mut c) = agy_head_cache().lock() {
            c.entries.remove(path);
        }
        return Vec::new();
    };
    if !st.file_type().is_file() {
        if let Ok(mut c) = agy_head_cache().lock() {
            c.entries.remove(path);
        }
        return Vec::new();
    }
    let stamp = file_stamp(&st);
    let settled = stamp_settled(&st);
    let held = agy_head_cache().lock().ok().and_then(|mut c| {
        let matched = c.entries.get(path).is_some_and(|e| e.dev == st.dev() && e.ino == st.ino());
        if !matched {
            return None;
        }
        c.tick = c.tick.wrapping_add(1);
        let tick = c.tick;
        let e = c.entries.get_mut(path)?;
        e.tick = tick;
        Some((e.head_len, e.stamp, e.proof.clone(), e.complete, e.candidates.clone()))
    });
    if let Some((head_len, cached_stamp, proof, complete, candidates)) = held {
        if cached_stamp == stamp && settled {
            return candidates;
        }
        if complete && st.len() > 4096 && st.len() >= head_len && !proof.is_empty() {
            if let Ok((mut f, _)) = open_regular(path) {
                let mut check = vec![0u8; proof.len()];
                if f.read_exact(&mut check).is_ok() && check == proof {
                    return candidates;
                }
            }
        }
    }
    let (candidates, head_len, proof, complete) = read_agy_head_candidates(path, cid);
    if let Ok(mut c) = agy_head_cache().lock() {
        c.upsert(
            path.to_path_buf(),
            AgyHeadEntry {
                tick: 0,
                dev: st.dev(),
                ino: st.ino(),
                head_len,
                stamp,
                proof,
                complete,
                candidates: candidates.clone(),
            },
        );
    }
    candidates
}

fn agy_msg_senders_cached(msg_dir: &Path, cid: &str) -> Vec<String> {
    let Ok(dir_st) = fs::metadata(msg_dir) else {
        if let Ok(mut c) = agy_msg_cache().lock() {
            c.entries.remove(msg_dir);
        }
        return Vec::new();
    };
    let stamp = file_stamp(&dir_st);
    let settled = stamp_settled(&dir_st);
    if settled {
        if let Ok(mut c) = agy_msg_cache().lock() {
            if c.entries.get(msg_dir).is_some_and(|(_, s, _)| *s == stamp) {
                c.tick = c.tick.wrapping_add(1);
                let tick = c.tick;
                if let Some(entry) = c.entries.get_mut(msg_dir) {
                    entry.0 = tick;
                    return entry.2.clone();
                }
            }
        }
    }
    let mut candidates = Vec::new();
    let names = fs::read_dir(msg_dir).into_iter().flatten().flatten();
    let names = names.filter(|e| e.file_name().to_string_lossy().ends_with(".json") && e.file_name() != "read.json").take(8);
    for entry in names {
        let doc = read_head(&entry.path(), 65536).and_then(|b| serde_json::from_slice::<Value>(&b).ok());
        let sender = doc.as_ref().and_then(|d| d.get("sender")?.as_str()).unwrap_or_default();
        if !sender.is_empty() && ident(sender) == sender.len() && sender != cid && !candidates.contains(&sender.to_owned()) {
            candidates.push(sender.to_owned());
        }
    }
    if settled {
        if let Ok(mut c) = agy_msg_cache().lock() {
            c.upsert(msg_dir.to_path_buf(), stamp, candidates.clone());
        }
    }
    candidates
}

/// Whether agy opened this conversation in a pane of its own: it then keeps `<agy home>/presence/<id>.lock`, which
/// no helper has. A helper conversation a person resumes gets one, and is a main conversation from then on.
fn agy_opened(path: &str, cid: &str) -> bool {
    up(path, 5).join("presence").join(format!("{cid}.lock")).is_file()
}

fn agy_direct_parent(path: &str) -> Option<String> {
    let cid = agy_conversation_id(path)?;
    if agy_opened(path, &cid) {
        return None;
    }
    let brain = up(path, 4);
    let norm = normpath(path);
    let mut candidates = agy_head_candidates_cached(Path::new(&norm), &cid);
    if candidates.is_empty() {
        candidates = agy_msg_senders_cached(&brain.join(&cid).join(".system_generated/messages"), &cid);
    }
    candidates.into_iter().map(|s| agy_transcript(&brain, &s).to_string_lossy().into_owned())
        .find(|p| Path::new(p).is_file() && agy_has_child(p, &cid))
}

/// The conversation that spawned the one a hook `payload` names, by agy's own records: `{"parent": id}` for a helper,
/// `{"parent": null}` for a conversation agy opened in a pane, or `{"unread": why}`.
pub(crate) fn caller_parent(payload: &Value) -> Value {
    let named = payload.get("transcript_path").and_then(Value::as_str).and_then(agy_transcript_of);
    let Some((own, cid)) = named.and_then(|own| agy_conversation_id(&own).map(|cid| (own, cid))) else {
        return json!({"unread": "the call names no agy transcript"});
    };
    if agy_opened(&own, &cid) {
        return json!({"parent": null});
    }
    match agy_direct_parent(&own).and_then(|p| agy_conversation_id(&p)) {
        Some(parent) => json!({"parent": parent}),
        None => json!({"unread": "no pane opened the conversation and no record names its parent"}),
    }
}

pub(crate) fn agy_parent_transcript(path: &str, hint: Option<&str>) -> Option<String> {
    let start = normpath(&agy_transcript_of(path)?);
    let (mut cur, mut seen) = (start.clone(), vec![start.clone()]);
    for _ in 0..4 {
        let Some(parent) = agy_direct_parent(&cur).map(|p| normpath(&p)) else { break };
        if seen.contains(&parent) {
            break;
        }
        seen.push(parent.clone());
        cur = parent;
    }
    if let Some(hint) = hint.filter(|_| cur == start).and_then(agy_transcript_of).map(|h| normpath(&h)) {
        if hint != cur && agy_conversation_id(&cur).is_some_and(|cid| agy_has_child(&hint, &cid)) {
            return agy_parent_transcript(&hint, None);
        }
    }
    Some(cur)
}

fn agy_killed(parent_dir: &Path, cid: &str) -> bool {
    let doc = read_head(&parent_dir.join(".system_generated/subagents").join(format!("{cid}.json")), 16384);
    doc.and_then(|b| serde_json::from_slice::<Value>(&b).ok()).is_some_and(|d| d["state"] == "SUBAGENT_STATE_KILLED")
}

/// Progressive tail probe sizes for [`agy_is_running`]: most AGY transcript records sit well inside 4 KiB,
/// so probing 4 KiB -> 16 KiB -> `k.tail_bytes` cuts cold/evicted reads up to 16x and shrinks `PLANNER_TAIL_CACHE`
/// entry size while returning the mathematically identical last complete JSON object.
const AGY_TAIL_STEPS: [u64; 2] = [4 * 1024, 16 * 1024];

/// An agy child's (running, waiting) verdict.
fn agy_is_running(path: &Path, k: &Knobs, deadline: Option<Instant>) -> Result<(bool, bool), Unread> {
    let mut steps = [0u64; 3];
    let mut n_steps = 0usize;
    for &s in &AGY_TAIL_STEPS {
        if s < k.tail_bytes {
            steps[n_steps] = s;
            n_steps += 1;
        }
    }
    steps[n_steps] = k.tail_bytes;
    n_steps += 1;

    let mut last: Option<Value> = None;
    for &step in &steps[..n_steps] {
        let lines = tail(path, step).ok_or_else(|| Unread("transcript.jsonl did not read".into()))?;
        last = lines
            .iter()
            .rev()
            .filter(|l| !l.trim().is_empty())
            .find_map(|l| serde_json::from_str::<Value>(l).ok().filter(Value::is_object));
        if last.is_some() || step >= k.tail_bytes {
            break;
        }
        if fs::symlink_metadata(path).is_ok_and(|m| m.len() <= step) {
            break;
        }
    }
    let falsy = |v: &Value| match v {
        Value::Null | Value::Bool(false) => true,
        Value::Array(a) => a.is_empty(),
        Value::Object(o) => o.is_empty(),
        Value::String(s) => s.is_empty(),
        Value::Number(n) => n.as_f64() == Some(0.0),
        Value::Bool(true) => false,
    };
    if !last.is_some_and(|r| r["type"] == "PLANNER_RESPONSE" && r["status"] == "DONE" && falsy(&r["tool_calls"])) {
        return Ok((true, false));
    }
    let waiting = !agy_ledger_cached(path, deadline)?.open.is_empty();
    if !waiting {
        evict_planner_tail(path);
    }
    Ok((waiting, waiting))
}

pub fn agy_session(pid: i64, proc: &Path) -> Option<Map<String, Value>> {
    if pid <= 0 {
        return None;
    }
    let mut roots = BTreeSet::new();
    for entry in fs::read_dir(proc.join(pid.to_string()).join("fd")).ok()?.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else { continue };
        let target = target.to_string_lossy().into_owned();
        let Some((home, lock)) = target.rsplit_once("/presence/") else { continue };
        let Some(id) = lock.strip_suffix(".lock") else { continue };
        if home.is_empty() || !(8..=64).contains(&id.len()) || !id.bytes().all(|c| c.is_ascii_hexdigit() || c == b'-') {
            continue;
        }
        let path = agy_transcript(&Path::new(home).join("brain"), id).to_string_lossy().into_owned();
        if Path::new(&path).is_file() {
            roots.insert(normpath(&agy_parent_transcript(&path, None).unwrap_or(path)));
        }
    }
    let [path] = Vec::from_iter(roots).try_into().ok()?;
    let mut got = Map::new();
    got.insert("session_id".into(), json!(agy_conversation_id(&path)));
    got.insert("transcript_path".into(), json!(path));
    Some(got)
}

impl Census {
    fn agy_ids(&mut self, parent: &Path, deadline: Option<Instant>) -> Result<Vec<String>, Unread> {
        agy_ledger_cached(parent, deadline).map(|l| l.ids)
    }

    fn agy_killed_cached(&mut self, parent_dir: &Path, cid: &str) -> bool {
        let desc = parent_dir.join(".system_generated/subagents").join(format!("{cid}.json"));
        let Ok(st) = fs::symlink_metadata(&desc) else {
            self.agy_killed.remove(&desc);
            return false;
        };
        if !st.file_type().is_file() {
            self.agy_killed.remove(&desc);
            return false;
        }
        let stamp = file_stamp(&st);
        let settled = stamp_settled(&st);
        if settled {
            if let Some((cached, killed)) = self.agy_killed.get(&desc) {
                if *cached == stamp {
                    return *killed;
                }
            }
        }
        let killed = agy_killed(parent_dir, cid);
        if settled {
            keep(&mut self.agy_killed, desc, (stamp, killed));
        }
        killed
    }

    fn agy_is_running_cached(&mut self, child: &Path, k: &Knobs, deadline: Option<Instant>) -> Result<(bool, bool), Unread> {
        let Ok(st) = fs::symlink_metadata(child) else {
            self.agy_tails.remove(child);
            return agy_is_running(child, k, deadline);
        };
        if !st.file_type().is_file() {
            self.agy_tails.remove(child);
            return agy_is_running(child, k, deadline);
        }
        let stamp = file_stamp(&st);
        let settled = stamp_settled(&st);
        if settled {
            if let Some((cached, tail_b, running)) = self.agy_tails.get(child) {
                if *cached == stamp && *tail_b == k.tail_bytes {
                    return Ok(*running);
                }
            }
        }
        let running = agy_is_running(child, k, deadline)?;
        if settled {
            keep(&mut self.agy_tails, child.to_path_buf(), (stamp, k.tail_bytes, running));
        }
        Ok(running)
    }

    #[allow(clippy::type_complexity)]
    fn agy_walk(&mut self, tpath: &str, enough: Option<u64>, now: f64, k: &Knobs, deadline: Instant)
                -> Result<Vec<(String, PathBuf, Option<(bool, bool)>)>, (&'static str, &'static str, String)> {
        let walk = |how: String| ("census-walk", "the agy subagent transcript walk", how);
        let parent = agy_parent_transcript(tpath, None).unwrap_or_else(|| tpath.to_owned());
        // A conversation whose transcript is not there says nothing of its helpers: UNKNOWN, never none.
        if fs::symlink_metadata(&parent).is_err() {
            return Err(("agy-transcript", "the agy conversation transcript", format!("{parent} is not there")));
        }
        let brain = up(&parent, 4);
        // A live PID can release this conversation, and an unheld lock can be acquired before the next count.
        // Share proof across the tree, never across walks; no lock-table read for an empty tree.
        let started = std::cell::LazyCell::new(|| fleetd_tasks::lane_census::agy_process(&parent).map(|(_, at, _)| at));
        let (mut out, mut working, mut seen) = (Vec::new(), 0u64, BTreeSet::new());
        let mut parents = vec![(parent.clone(), 0usize)];
        while let Some((parent, depth)) = parents.pop() {
            let parent_dir = up(&parent, 3);
            let ids = self.agy_ids(Path::new(&parent), Some(deadline)).map_err(|Unread(how)| walk(how))?;
            for cid in ids {
                if Instant::now() >= deadline {
                    return Err(walk("budget".into()));
                }
                if !seen.insert(cid.clone()) {
                    continue;
                }
                let child = agy_transcript(&brain, &cid);
                let st = match fs::metadata(&child) {
                    Ok(st) => st,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                    Err(_) => return Err(walk(child.to_string_lossy().into_owned())),
                };
                if now - mtime(&st) >= k.live_max_age_s {
                    continue;
                }
                if depth < AGY_NEST_MAX && brain.join(&cid).join(".system_generated/subagents").is_dir() {
                    parents.push((child.to_string_lossy().into_owned(), depth + 1));
                }
                let verdict = if self.agy_killed_cached(&parent_dir, &cid) || started.is_some_and(|at| mtime(&st) < at) {
                    Some((false, false))
                } else {
                    match self.agy_is_running_cached(&child, k, Some(deadline)) {
                        Ok(verdict) => Some(verdict),
                        Err(Unread(how)) if how == "budget" => return Err(walk(how)),
                        Err(_) => None,
                    }
                };
                working += u64::from(verdict == Some((true, false)));
                out.push((cid, child, verdict));
                if verdict.is_some_and(|v| v.0) && enough.is_some_and(|e| working >= e) {
                    return Ok(out);
                }
            }
        }
        Ok(out)
    }

    fn agy_count(&mut self, tpath: &str, enough: Option<u64>, now: f64, k: &Knobs, why: &mut Map<String, Value>,
                 parts: &mut Map<String, Value>) -> Option<u64> {
        let start = Instant::now();
        let walked = self.agy_walk(tpath, enough, now, k, budget_deadline(start, k.count_budget_s)).and_then(|rows| {
            let verdicts: Option<Vec<(bool, bool)>> = rows.into_iter().map(|(_, _, verdict)| verdict).collect();
            verdicts.ok_or_else(|| ("child-tail", "an agy child transcript tail", "transcript.jsonl did not read".to_owned()))
        });
        let verdicts = match walked {
            Ok(verdicts) => verdicts,
            Err((reader, what, how)) => {
                set(why, reader, what, &how);
                why.insert("ms".into(), json!(start.elapsed().as_millis() as u64));
                return None;
            }
        };
        let count = verdicts.iter().filter(|v| v.0).count() as u64;
        let waiting = verdicts.iter().filter(|v| v.0 && v.1).count() as u64;
        parts.extend([("working".into(), json!(count - waiting)), ("waiting".into(), json!(waiting))]);
        if enough.is_some_and(|e| count > 0 && count - waiting >= e) {
            parts.insert("partial".into(), json!(true));
        }
        Some(count)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn knobs() -> Knobs {
        Knobs::of(&Settings::empty())
    }

    #[test]
    fn rest_reader_counts_real_child_transcripts_and_keeps_unread_distinct() {
        let root = std::env::temp_dir().join(format!("fleet-rest-census-{}", std::process::id()));
        let session = format!("rest-fixture-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        let subs = parent.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let child = subs.join("agent-a.jsonl");
        let read = rest_reader(&root);
        let path = parent.to_str().unwrap();
        let write = |reason: &str, content: Value| {
            let line = json!({"type": "assistant", "message": {"stop_reason": reason, "content": [content]}});
            fs::write(&child, format!("{line}\n")).unwrap();
        };
        write("tool_use", json!({"type": "tool_use"}));
        assert_eq!(read(&session, path, 30.0), Ok(1));
        write("end_turn", json!({"type": "text", "text": "done"}));
        assert_eq!(read(&session, path, 30.0), Ok(0));
        assert!(read(&session, path, 0.0).unwrap_err().contains("budget"));
        for bad in [-1.0, f64::NAN, f64::INFINITY, 1e308] {
            assert!(read(&session, path, bad).is_err());
        }
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn helpers_lists_each_running_helper_by_its_own_words_and_state() {
        let root = std::env::temp_dir().join(format!("fleet-helpers-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let session = format!("helpers-fixture-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        let subs = parent.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let stamp = "2026-12-26T00:00:00Z";
        let now = fleetd_infra::time::UtcTimestamp::parse_rfc3339(stamp).unwrap().as_unix_f64() + 660.0;

        // Waits for a job: an open background shell, never told it ended.
        let job = subs.join("agent-job.jsonl");
        fs::write(&job, format!("{}\n{}\n",
            json!({"type": "user", "timestamp": stamp, "toolUseResult": {"backgroundTaskId": "shell-42"},
                   "message": {"content": [{"type": "tool_result"}]}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "end_turn",
                   "content": [{"type": "text", "text": "I will watch the job and report back."}]}}))).unwrap();

        // Silent 11 minutes: last wrote at `stamp`, still running, no shell, no question.
        let silent = subs.join("agent-silent.jsonl");
        fs::write(&silent, format!("{}\n",
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c1", "name": "Bash",
                                "input": {"description": "check the log", "command": "tail -f out.log"}}]}})))
            .unwrap();

        // Asks the agent: a script stands at a permission question.
        let asked = subs.join("agent-asked.jsonl");
        fs::write(&asked, format!("{}\n{}\n\n",
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "q1", "name": "Eval",
                                "input": {"description": "run the build script"}}]}}),
            json!({"type": "user", "timestamp": stamp, "message": {"content": [
                {"type": "tool_result", "tool_use_id": "q1",
                 "content": format!("Poll <event kind=\"repl-status\">eval #7 started after 60s {PROMPT_WORDS}")}]}})))
            .unwrap();

        let payload = json!({"session_id": session, "transcript_path": parent.to_string_lossy()});
        let mut k = knobs();
        k.live_max_age_s = f64::INFINITY;
        let lines = Census::default().helpers(&payload, now, &k).unwrap();
        assert_eq!(lines.len(), 3, "{lines:?}");
        let find = |id: &str| lines.iter().find(|l| l["id"].as_str() == Some(id)).unwrap_or_else(|| panic!("no {id}: {lines:?}"));

        let job = find("job");
        assert_eq!(job["state"], json!("waits for its background shell"), "{job:?}");
        assert_eq!(job["act"], json!("I will watch the job and report back."), "{job:?}");

        let silent = find("silent");
        assert_eq!(silent["state"], json!("working"), "{silent:?}");
        assert_eq!(silent["act"], json!("check the log"), "{silent:?}");
        assert_eq!(silent["age_s"], json!(660.0), "{silent:?}");

        let asked = find("asked");
        assert_eq!(asked["state"], json!("stands at a permission question"), "{asked:?}");
        assert_eq!(asked["act"], json!("run the build script"), "{asked:?}");

        // The criterion's order: the one that waits for the agent first; then the one with no act over ten minutes
        // (660s) and nothing it waits for; then the rest - the job waiter is old too, but waits for its shell, not
        // the agent, so it stays last. RED ON THE UNSORTED LIST: the walk's own id order reads asked, job, silent.
        let at = |id: &str| lines.iter().position(|l| l["id"].as_str() == Some(id)).unwrap_or_else(|| panic!("no {id}: {lines:?}"));
        assert!(at("asked") < at("silent") && at("silent") < at("job"), "{lines:?}");

        fs::remove_dir_all(&root).unwrap();
    }

    /// A helper whose last call is a wait keeps the act it last said in its own words.
    ///
    /// RED ON THE OLD SOURCE: `tail_walk` overwrites `last_desc` on every `tool_use`, so a last call without a
    /// description (the wait) wipes the described call's act and `last_act` reads empty although the helper said words.
    /// The fix keeps the last described call's description and the last written sentence instead of wiping them.
    #[test]
    fn a_helper_whose_last_call_is_a_wait_keeps_its_last_act_in_its_own_words() {
        let root = std::env::temp_dir().join(format!("fleet-helpers-wait-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let session = format!("helpers-wait-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        let subs = parent.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let stamp = "2026-12-27T00:00:00Z";
        let now = fleetd_infra::time::UtcTimestamp::parse_rfc3339(stamp).unwrap().as_unix_f64() + 30.0;

        // A described call, then a last call that is a wait: no description, no text of its own.
        let waiter = subs.join("agent-wait.jsonl");
        fs::write(&waiter, format!("{}\n{}\n",
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c1", "name": "Bash",
                                "input": {"description": "check the log", "command": "tail -f out.log"}}]}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c2", "name": "Bash",
                                "input": {"command": "sleep 30"}}]}}))).unwrap();

        // A written sentence, then a last call that is a wait: the sentence is the last act in its own words and the
        // wait record carries no text of its own to reset it to.
        let said = subs.join("agent-said.jsonl");
        fs::write(&said, format!("{}\n{}\n",
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "text", "text": "I am waiting for the job"}]}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c3", "name": "Bash",
                                "input": {"command": "sleep 30"}}]}}))).unwrap();

        // An injected note (a user record's text) is not the helper's own words: a described call after it is the act,
        // and the note does not stand over it.
        let noted = subs.join("agent-noted.jsonl");
        fs::write(&noted, format!("{}\n{}\n",
            json!({"type": "user", "timestamp": stamp, "message": {"content": [
                   {"type": "text", "text": "<task-notification>a note from outside</task-notification>"}]}}),
            json!({"type": "assistant", "timestamp": stamp, "message": {"stop_reason": "tool_use",
                   "content": [{"type": "tool_use", "id": "c4", "name": "Bash",
                                "input": {"description": "read the result", "command": "cat out"}}]}}))).unwrap();

        let payload = json!({"session_id": session, "transcript_path": parent.to_string_lossy()});
        let mut k = knobs();
        k.live_max_age_s = f64::INFINITY;
        let lines = Census::default().helpers(&payload, now, &k).unwrap();
        assert_eq!(lines.len(), 3, "{lines:?}");
        let find = |id: &str| lines.iter().find(|l| l["id"].as_str() == Some(id)).unwrap_or_else(|| panic!("no {id}: {lines:?}"));
        // The act stays the last one said in its own words; the later wait does not wipe it.
        assert_eq!(find("wait")["act"], json!("check the log"), "{lines:?}");
        // A written sentence is the last act in its own words; the later wait does not reset it to empty.
        assert_eq!(find("said")["act"], json!("I am waiting for the job"), "{lines:?}");
        // The injected note is not the helper's own words; the described call after it is the act.
        assert_eq!(find("noted")["act"], json!("read the result"), "{lines:?}");

        fs::remove_dir_all(&root).unwrap();
    }

    /// RED ON THE OLD SOURCE: the takes are counted only when the knobs name their root (`reserving`). A census built
    /// from the plain `Knobs::of` reads the disk alone (1, not 3), which is the snapshot a concurrent launch saw.
    #[test]
    fn the_spawn_door_takes_count_beside_the_census_and_an_unread_one_is_unknown() {
        let root = std::env::temp_dir().join(format!("reserve-census-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let session = format!("reserve-fixture-{}", std::process::id());
        let parent = root.join(format!("projects/p/{session}.jsonl"));
        let subs = parent.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let child = subs.join("agent-a.jsonl");
        let line = json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}});
        fs::write(&child, format!("{line}\n")).unwrap();
        let payload = json!({"session_id": session, "transcript_path": parent.to_string_lossy()});
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let k = knobs().reserving(&root);
        let mut census = Census::default();
        assert_eq!(census.live(&payload, None, now, &k)["live"], json!(1), "the disk count alone");
        // Two launches have taken lanes and their subagent records are not on disk yet.
        let path = fleetd_infra::spawnreserve::path(&root);
        let take = |id: &str| fleetd_infra::spawnreserve::Take { id: id.into(), at: now, session: None, seat: None, root: Some(subs.to_string_lossy().into_owned()), rows: Vec::new(), kind: None };
        fleetd_infra::spawnreserve::under_lock(&path, |takes| {
            takes.insert("toolu_1".into(), take("toolu_1"));
            takes.insert("toolu_2".into(), take("toolu_2"));
        })
        .unwrap();
        let counted = census.live(&payload, None, now, &k);
        assert_eq!(counted["live"], json!(3), "1 live + 2 reserved: {counted}");
        assert_eq!(counted["parts"]["reserved"], json!(2));
        // The same record under a census that names no root is the snapshot a launch used to judge on: the disk alone.
        assert_eq!(census.live(&payload, None, now, &knobs())["live"], json!(1), "no root: the takes are invisible");
        // Past the TTL a take holds no lane.
        assert_eq!(census.live(&payload, None, now + 10_000.0, &k)["live"], json!(1));
        // A corrupt record is UNKNOWN with its reason, never a confident zero.
        fs::write(&path, "{not json").unwrap();
        let unread = census.live(&payload, None, now, &k);
        assert_eq!(unread["live"], Value::Null, "{unread}");
        assert_eq!(unread["why"]["reader"], json!("spawn-reservation"));
        // A census that does not reserve (the rest reader, every non-door reader) counts the disk alone.
        assert_eq!(census.live(&payload, None, now, &knobs())["live"], json!(1));
        fs::remove_dir_all(&root).unwrap();
    }

    /// Two censuses in one window take one pass, and a pass over processes that did not change reads no command line a
    /// second time.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_unchanged_process_table_is_not_read_again() {
        const SHELLS: usize = 20;
        const ARGV: usize = 6000;
        let dir = std::env::temp_dir().join(format!("census-held-once-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let tasks = dir.join("sess-held-once/tasks");
        fs::create_dir_all(&tasks).unwrap();
        let mut kids: Vec<std::process::Child> = (0..SHELLS)
            .map(|i| {
                std::process::Command::new("sh")
                    .args(["-c", "read line", "sh", &"x".repeat(ARGV)])
                    .stdin(std::process::Stdio::piped())
                    .stdout(fs::File::create(tasks.join(format!("b{i:08}.output"))).unwrap())
                    .spawn()
                    .unwrap()
            })
            .collect();
        let read = |c: &mut Census, window: f64| {
            let k = Knobs { shell_snapshot_s: window, ..knobs() };
            let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
            let seen = c.held_shells("sess-held-once", &k).expect("/proc reads").len();
            (seen, fleetd_infra::proc::thread_read_bytes().expect("rchar") - before)
        };
        let (mut one, mut two) = (Census::default(), Census::default());
        let first = read(&mut one, 0.0);
        let again = read(&mut one, 0.0);
        let other = read(&mut two, 60.0);
        for kid in &mut kids {
            let _ = kid.kill();
            let _ = kid.wait();
        }
        let _ = fs::remove_dir_all(&dir);
        println!("held shells and bytes read: first {first:?}, the next pass {again:?}, another census in the window {other:?}");
        assert_eq!((first.0, again.0, other.0), (SHELLS, SHELLS, SHELLS), "every pass sees every shell");
        assert!(again.1 < (SHELLS * ARGV / 4) as u64, "the next pass read {} bytes: the command lines again", again.1);
        assert!(other.1 < ARGV as u64, "another census in the window read {} bytes: a pass of its own", other.1);
    }

    /// A fold, a relaunch and a rest each end a harness, so each must see a shell started since the pass every other census
    /// of the window still answers from: a stale answer here ends running work.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_fold_and_a_rest_see_a_shell_started_since_the_shared_pass() {
        let root = temp_dir("fresh-pass");
        let sid = format!("fresh-pass-{}", std::process::id());
        fs::write(root.join("settings.json"), json!({"subagent_cap.shell_snapshot_s": 60}).to_string()).unwrap();
        // A process of its own stands in for the harness that holds the session: this test's would claim the shells the
        // tests beside it start, which descend from it.
        let mut harness = std::process::Command::new("sleep").arg("60").spawn().unwrap();
        let pid = i64::from(harness.id());
        let born = stat_field(Path::new("/proc"), pid, 19).unwrap();
        fs::create_dir_all(root.join("sessions")).unwrap();
        fs::write(root.join(format!("sessions/{pid}.json")), json!({
            "sessionId": sid, "pid": pid, "procStart": born, "startedAt": 1000
        }).to_string()).unwrap();
        // A finished subagent that started the shell, marked finished in meta.json (as Claude Code writes on turn end)
        // so only the process table says its shell lives once spawned below.
        let transcript = root.join(format!("projects/p/{sid}.jsonl"));
        let subs = transcript.with_extension("").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        fs::write(&transcript, "").unwrap();
        let start = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "bfresh001"}, "message": {"content": [{"type": "tool_result"}]}});
        let busy = json!({"type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "text", "text": "x".repeat(4000)}]}});
        let end = json!({"type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}});
        fs::write(subs.join("agent-a.jsonl"), format!("{start}\n{}{end}\n", format!("{busy}\n").repeat(75))).unwrap();
        fs::write(subs.join("agent-a.meta.json"), json!({"finished": true}).to_string()).unwrap();

        let (rest, fold) = (rest_reader(&root), background_censuses(&root));
        let own = BTreeSet::from([sid.clone()]);
        let ask = || (rest(&sid, transcript.to_str().unwrap(), 30.0), (fold.settle)(&transcript, &own));
        assert_eq!(ask(), (Ok(0), Some(Vec::new())), "nothing runs yet, and each census now holds a pass good for 60 s");

        let tasks = root.join(format!("out/{sid}/tasks"));
        fs::create_dir_all(&tasks).unwrap();
        let mut shell = std::process::Command::new("sleep")
            .arg("60")
            .stdout(fs::File::create(tasks.join("bfresh001.output")).unwrap())
            .spawn()
            .unwrap();
        let (rested, settled) = ask();
        let shell_pid = shell.id();
        for child in [&mut shell, &mut harness] {
            let _ = child.kill();
            let _ = child.wait();
        }
        assert_eq!(rested, Ok(1), "a rest counts the shell started since");
        assert_eq!(settled, Some(vec![format!("shell bfresh001 of session {sid} (pid {shell_pid})")]), "a fold and a relaunch name it");
        let _ = fs::remove_dir_all(&root);
    }

    /// What a pass keeps of a command line is the process image's: an exec under the same pid and start, and a reused pid,
    /// are read again, and a process that is gone is forgotten.
    #[test]
    fn a_kept_command_line_ends_with_its_process_image() {
        let dir = temp_dir("holder-image");
        let out = dir.join("sess/tasks/b1.output");
        fs::create_dir_all(out.parent().unwrap()).unwrap();
        fs::write(&out, b"").unwrap();
        let proc = dir.join("proc");
        fs::create_dir_all(proc.join("400/fd")).unwrap();
        fs::create_dir_all(proc.join("400/task/400")).unwrap();
        fs::create_dir_all(proc.join("401")).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        std::os::unix::fs::symlink(&out, proc.join("400/fd/1")).unwrap();
        fs::write(proc.join("400/task/400/children"), "401\n").unwrap();
        let put = |pid: i64, name: &str, born: u64, argv_at: u64, argv: &[u8]| {
            let zeros = |n: usize| " 0".repeat(n);
            // After the name: field 4 is the parent, 22 the start, 48 and 49 the argv's two ends.
            let line = format!("{pid} ({name}) S 1{} {born}{} {argv_at} {}\n", zeros(17), zeros(25), argv_at + argv.len() as u64);
            fs::write(proc.join(format!("{pid}/stat")), line).unwrap();
            fs::write(proc.join(format!("{pid}/cmdline")), argv).unwrap();
        };
        let wrapper: &[u8] = b"bash\0/tmp/shell-snapshots/snapshot-bash-1.sh\0";
        let mut told = HashMap::new();
        let mut live = || held_shell_snapshot(&proc, &mut told).unwrap().contains_key("sess");
        put(400, "bash", 500, 9000, wrapper);
        put(401, "bash", 600, 8000, b"bash\0work.sh\0");
        assert!(live(), "a wrapper whose child works is live");
        put(401, "bash", 600, 7000, b"sleep\x0060\0");
        assert!(!live(), "the child became a sleep by exec: its argv moved, so it is read again");
        put(401, "bash", 700, 7000, b"cargo\0");
        assert!(live(), "another process took the pid: its start moved, so it is read again");
        // Kept while the image holds: the file's own bytes moved and nothing says so.
        fs::write(proc.join("401/cmdline"), b"sleep\x0060\0").unwrap();
        assert!(live(), "an unchanged image is not read again");
        fs::write(proc.join("400/task/400/children"), "").unwrap();
        assert!(!live());
        assert_eq!(told.keys().copied().collect::<Vec<_>>(), [400], "a process no pass met is forgotten");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Work per count is bounded: N counts inside `subagent_cap.shell_snapshot_s` take one pass over /proc, not N.
    #[test]
    fn counts_inside_the_snapshot_window_share_one_proc_pass() {
        let mut k = knobs();
        k.shell_snapshot_s = 60.0;
        let mut c = Census::default();
        for _ in 0..50 {
            c.held_shells("no-such-session", &k).expect("/proc reads");
        }
        assert_eq!(c.walks, 1, "50 counts in one window walked /proc {} times", c.walks);
        k.shell_snapshot_s = 0.0;
        for _ in 0..3 {
            c.held_shells("no-such-session", &k).expect("/proc reads");
        }
        assert_eq!(c.walks, 4, "a window of 0 walks /proc at every count (the rollback)");
    }

    #[test]
    fn cached_harness_started_verifies_live_pid_without_rewalking_proc_and_invalidates_on_exit() {
        let root = std::env::temp_dir().join(format!("fleet-harness-cache-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let sess = home.join("projects/p/sid-live");
        let proc = root.join("proc");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(proc.join("42")).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        let stat_line = |ticks: u64| {
            let mut s = "42 (claude) S".to_owned();
            for i in 1..=20 {
                s.push(' ');
                if i == 19 {
                    s.push_str(&ticks.to_string());
                } else {
                    s.push('0');
                }
            }
            s
        };
        fs::write(proc.join("42/cmdline"), b"claude\0--resume\0sid-live\0").unwrap();
        fs::write(proc.join("42/environ"), format!("CLAUDE_CONFIG_DIR={}\0", home.display())).unwrap();
        fs::write(proc.join("42/stat"), stat_line(100)).unwrap();

        let mut k = knobs();
        k.shell_snapshot_s = 60.0;
        let mut c = Census::default();
        // Cold lookup finds pid 42 via /proc resume fallback (1 walk).
        assert_eq!(c.cached_harness_started(&sess, &proc, &k), Some(1700000001.0));
        assert_eq!(c.harness_walks, 1);
        // Repeated lookups within shell_snapshot_s perform 0 extra walks.
        for _ in 0..10 {
            assert_eq!(c.cached_harness_started(&sess, &proc, &k), Some(1700000001.0));
        }
        assert_eq!(c.harness_walks, 1);

        // Even past shell_snapshot_s, a still-live PID verifies via /proc/42/stat without re-walking /proc!
        k.shell_snapshot_s = 0.0001;
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(c.cached_harness_started(&sess, &proc, &k), Some(1700000001.0));
        assert_eq!(c.harness_walks, 1, "still-live PID must verify via stat without re-walking /proc");

        // When pid 42 exits (or its procStart ticks change on PID reuse), cache invalidates immediately.
        fs::remove_dir_all(proc.join("42")).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(2));
        assert_eq!(c.cached_harness_started(&sess, &proc, &k), None);
        assert_eq!(c.harness_walks, 2, "dead PID must trigger a fresh lookup");

        // Rollback: shell_snapshot_s == 0.0 always walks fresh.
        k.shell_snapshot_s = 0.0;
        let _ = c.cached_harness_started(&sess, &proc, &k);
        let _ = c.cached_harness_started(&sess, &proc, &k);
        assert_eq!(c.harness_walks, 4);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_index_filters_uid_caches_empty_results_and_shares_single_proc_scan() {
        let root = std::env::temp_dir().join(format!("fleet-resume-index-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let sess_a = home.join("projects/p/sid-missing-a");
        let sess_b = home.join("projects/p/sid-missing-b");
        let sess_live = home.join("projects/p/sid-present");
        let proc = root.join("proc");
        fs::create_dir_all(home.join("sessions")).unwrap();
        fs::create_dir_all(&sess_a).unwrap();
        fs::create_dir_all(&sess_b).unwrap();
        fs::create_dir_all(&sess_live).unwrap();
        fs::create_dir_all(proc.join("55")).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        let stat_line = "55 (claude) S 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 200 0";
        fs::write(proc.join("55/cmdline"), b"claude\0--resume=sid-present\0").unwrap();
        fs::write(proc.join("55/environ"), format!("CLAUDE_CONFIG_DIR={}\0", home.display())).unwrap();
        fs::write(proc.join("55/stat"), stat_line).unwrap();

        // 1. UID filter skips PIDs owned by another UID before reading cmdline.
        let own_uid = current_effective_uid().unwrap();
        let skipped = harnesses_from_resume_with_uid(&sess_live, &proc, &home.join("projects"), Some(own_uid.wrapping_add(1)));
        assert_eq!(skipped, Some(Vec::new()), "non-matching UID must be skipped");
        let matched = harnesses_from_resume_with_uid(&sess_live, &proc, &home.join("projects"), Some(own_uid));
        assert_eq!(matched.as_ref().map(Vec::len), Some(1), "matching UID must be found");

        // 2. Shared ResumeIndex walks /proc ONCE across multiple sessions and caches empty results past short shell_snapshot_s.
        let mut k = knobs();
        k.shell_snapshot_s = 0.0001; // tiny snapshot window; empty results + shared index stay cached for >= 15s
        let mut c = Census::default();
        assert_eq!(c.cached_harness_started(&sess_a, &proc, &k), None);
        assert_eq!(c.resume_proc_walks, 1);
        assert_eq!(c.harness_walks, 1);

        // Sleep past shell_snapshot_s (0.1 ms) — empty result MUST stay cached (no re-walk!).
        std::thread::sleep(std::time::Duration::from_millis(5));
        assert_eq!(c.cached_harness_started(&sess_a, &proc, &k), None);
        assert_eq!(c.harness_walks, 1, "empty result must stay cached for max(shell_snapshot_s, 15s)");
        assert_eq!(c.resume_proc_walks, 1);

        // Other sessions (both missing and present) reuse the SAME shared /proc ResumeIndex without re-scanning /proc!
        assert_eq!(c.cached_harness_started(&sess_b, &proc, &k), None);
        assert_eq!(c.cached_harness_started(&sess_live, &proc, &k), Some(1700000002.0));
        assert_eq!(c.resume_proc_walks, 1, "all sessions within 15s must share 1 /proc --resume scan");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn resume_index_bounds_non_harness_cmdlines_and_keeps_long_claude_cmdline() {
        let root = std::env::temp_dir().join(format!("resume-bounded-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let home = root.join("home");
        let proc = root.join("proc");
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&proc).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();

        // 10 non-harness `ssh` processes with 64 KiB cmdlines (640 KiB total).
        let big_ssh = format!("ssh\0-o\0BatchMode=yes\0{}\0", "p".repeat(65_536));
        for pid in 100..110 {
            let pdir = proc.join(pid.to_string());
            fs::create_dir_all(&pdir).unwrap();
            fs::write(pdir.join("cmdline"), big_ssh.as_bytes()).unwrap();
        }
        // 1 Claude harness whose argv[0] names `claude` with a >4 KiB prompt flag BEFORE `--resume`.
        let pdir = proc.join("200");
        fs::create_dir_all(&pdir).unwrap();
        let long_claude = format!(
            "/opt/claude/versions/2.1.348\0--append-system-prompt\0{}\0--resume\0sid-long\0",
            "x".repeat(6_000)
        );
        fs::write(pdir.join("cmdline"), long_claude.as_bytes()).unwrap();
        fs::write(pdir.join("environ"), format!("CLAUDE_CONFIG_DIR={}\0PAD={}\0", home.display(), "e".repeat(12_000))).unwrap();
        fs::write(pdir.join("stat"), "200 (2.1.348) S 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 0 200 0\n").unwrap();

        let own_uid = current_effective_uid();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let by_sid = scan_resume_index_with_prev(&proc, own_uid, &HashMap::new()).expect("scan succeeds");
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(by_sid.get("sid-long").map(Vec::len), Some(1), "long claude cmdline must still be matched");
        assert!(
            read < 160_000,
            "scan_resume_index over 10 x 64 KiB ssh cmdlines read {read} B (expected < 160 KiB)"
        );
        // Re-scanning with prev_envs populated reuses config_dir without re-reading the 12 KiB environ.
        let mut prev_envs = HashMap::new();
        for rp in by_sid.values().flatten() {
            prev_envs.insert((rp.pid, rp.ticks.clone()), rp.config_dir.clone());
        }
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let by_sid2 = scan_resume_index_with_prev(&proc, own_uid, &prev_envs).expect("second scan succeeds");
        let read2 = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert_eq!(by_sid2.get("sid-long").map(Vec::len), Some(1));
        assert!(
            read2 + 10_000 < read,
            "second scan with prev_envs should skip 12 KiB environ: first={read} B second={read2} B"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_tail_reads_working_finished_parked_and_interrupted_states() {
        let k = knobs();
        let lines = |v: &[Value]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let tool = json!({"type": "assistant", "timestamp": "t1", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}});
        let end = json!({"type": "assistant", "timestamp": "t2", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}});
        let think = json!({"type": "assistant", "timestamp": "t2", "message": {"stop_reason": "end_turn", "content": [{"type": "thinking"}]}});
        let bg = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b1"}, "message": {"content": [{"type": "tool_result"}]}});
        let stop = json!({"type": "user", "message": {"content": "[Request interrupted by user]"}});
        assert!(tail_walk(&lines(std::slice::from_ref(&tool)), &k).running);
        assert!(!tail_walk(&lines(&[tool.clone(), end.clone()]), &k).running);
        assert!(tail_walk(&lines(&[think]), &k).running, "a thinking-only end_turn is no finish");
        let parked = tail_walk(&lines(&[bg.clone(), end.clone()]), &k);
        assert!(parked.running && parked.waiting, "a turn ended over its own running shell waits");
        let note = json!({"type": "user", "message": {"content": format!("{NOTE}<task-id>b1</task-id>")}}).to_string();
        let mut reported = lines(&[bg, end]);
        reported.insert(1, note);
        assert!(!tail_walk(&reported, &k).running, "a reported shell parks nothing");
        assert!(!tail_walk(&lines(&[tool, stop]), &k).running);
        assert!(tail_walk(&[String::new()], &k).running, "a tail with no whole record proves nothing");
    }

    #[test]
    fn a_legacy_envelope_names_its_shell_and_quoted_output_names_none() {
        use fleetd_seats::helperdoor::bg_start;
        assert_eq!(bg_start("Command running in background with ID: abc_1.").as_deref(), Some("abc_1"));
        assert_eq!(
            bg_start("Command did not complete within its 120.5s timeout and was moved to the background (ID: x9). Output is being written to: /t/x9.output").as_deref(),
            Some("x9")
        );
        assert_eq!(bg_start("echo Command running in background with ID: abc."), None);
        assert_eq!(task_ids("<task-id>a/b-c</task-id> <task-id>x y</task-id>"), vec!["a/b-c".to_owned()]);
    }

    fn temp_dir(tag: &str) -> PathBuf {
        static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let dir = std::env::temp_dir().join(format!(
            "fleet-census-{tag}-{}-{}",
            std::process::id(),
            N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn the_carried_reader_counts_with_the_hourly_budget_and_the_door_keeps_its_own() {
        let root = temp_dir("carried-budget");
        let subs = root.join("sess-budget/subagents");
        fs::create_dir_all(&subs).unwrap();
        fs::write(
            subs.join("agent-budget.jsonl"),
            r#"{"type":"assistant","message":{"stop_reason":null,"content":[{"type":"tool_use","name":"Bash"}]}}"#,
        )
        .unwrap();
        // A budget past in any eye: the door's far too small to open one transcript, the hourly list's generous.
        fs::write(
            root.join("settings.json"),
            json!({
                "subagent_cap.count_budget_s": 1e-9,
                "subagent_cap.live_max_age_s": 0.0,
                "runnext.count_budget_s": 600.0,
            })
            .to_string(),
        )
        .unwrap();
        let (_census, carried) = helper_census_with_carried(&root);
        let door = helper_door_reader(&root);
        let rows = carried(&subs).expect("the carried reader counts with runnext.count_budget_s");
        assert_eq!(rows.len(), 1, "the carried reader read the one subagent");
        let why = door(&subs).expect_err("the spawn door still counts on its own budget");
        assert!(
            why.contains("subagent_cap.count_budget_s"),
            "the door's unread names its own budget, not the hourly list's: {why}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Real fold scanner and prefix census, with an inert process table and a seeded empty holders snapshot.
    /// Only the folded session has a registry row. Its copied source has the Workflow transcripts, so the
    /// legacy per-agent `before_harness` reader never resolves a source PID against the host process table.
    struct PrefixFixture {
        root: PathBuf,
        folded: PathBuf,
        source: PathBuf,
        flow: PathBuf,
        proc: PathBuf,
        knobs: Knobs,
        census: std::cell::RefCell<Census>,
    }

    impl PrefixFixture {
        fn new() -> Self {
            let root = temp_dir("prefix-workflow");
            let own = "11111111-2222-4333-8444-555555555555";
            let copied = "aaaaaaaa-1111-4111-8111-111111111111";
            let project = root.join("projects/p");
            let folded = project.join(format!("{own}.jsonl"));
            let source = project.join(format!("{copied}.jsonl"));
            let flow = project.join(copied).join("subagents/workflows/run-42");
            fs::create_dir_all(&flow).unwrap();
            fs::write(&folded, format!("{}\n", json!({
                "type": "user", "message": {"content": format!("[folded 2 tool calls, source lines 1-2 of {copied}]")}
            }))).unwrap();
            fs::write(folded.with_extension("rewind.json"), r#"{"lines_written":1}"#).unwrap();
            let proc = root.join("fake-proc");
            fs::create_dir_all(proc.join("42")).unwrap();
            // `stat_field(..., 19)` must match the recorded process birth ticks; no real PID is read.
            fs::write(proc.join("42/stat"), format!("42 (fixture) S{} 99\n", " 0".repeat(18))).unwrap();
            fs::create_dir_all(root.join("sessions")).unwrap();
            fs::write(root.join("sessions/42.json"), json!({
                "sessionId": own, "pid": 42, "procStart": "99", "startedAt": 1000
            }).to_string()).unwrap();
            let mut knobs = knobs();
            knobs.shell_snapshot_s = f64::INFINITY;
            knobs.tail_bytes = 64 << 10;
            knobs.notify_window_bytes = 64 << 10;
            knobs.stop_statuses = vec!["completed".into()];
            let census = std::cell::RefCell::new(Census {
                procs: Some((Instant::now(), Arc::default())), ..Census::default()
            });
            Self { root, folded, source, flow, proc, knobs, census }
        }

        fn work_and_count(&self) -> (Option<usize>, Option<usize>) {
            let counted = std::cell::Cell::new(None);
            let called = std::cell::Cell::new(false);
            let settle = |sessions: &BTreeSet<String>| {
                assert!(sessions.contains(self.source.file_stem().unwrap().to_str().unwrap()));
                assert!(sessions.contains(self.folded.file_stem().unwrap().to_str().unwrap()));
                let mut census = self.census.borrow_mut();
                let count = census.prefix_census(&self.folded, sessions, &self.knobs, &self.proc);
                assert_eq!(census.walks, 0, "the test must never refresh the host holders snapshot");
                counted.set(count.as_ref().map(Vec::len));
                called.set(true);
                count
            };
            let work = fleetd_seats::foldswitch::running_background(&self.folded, None, Some(&settle)).unwrap();
            assert!(called.get(), "this fold must take the copied-prefix settle arm");
            (work.map(|work| work.len()), counted.get())
        }

        fn write_child(&self, reason: &str) {
            let rec = json!({"type": "assistant", "timestamp": "2026-12-07T10:00:00Z", "message": {
                "stop_reason": reason, "content": [{"type": "text", "text": "fixture"}]
            }});
            fs::write(self.flow.join("agent-worker.jsonl"), format!("{rec}\n")).unwrap();
        }

        fn write_notice(&self, id: &str) {
            let rec = json!({"type": "queue-operation", "timestamp": "2026-12-07T10:00:01Z", "content":
                format!("<task-notification><task-id>{id}</task-id><status>completed</status></task-notification>")});
            fs::write(&self.source, format!("{rec}\n")).unwrap();
        }
    }

    impl Drop for PrefixFixture {
        fn drop(&mut self) { let _ = fs::remove_dir_all(&self.root); }
    }

    /// A Workflow helper that hands back its answer by a tool ends on that tool's result, which reads as running; the
    /// run's own journal says it ended, or failed. One it only started still lives, whatever other ids the journal ends.
    #[test]
    fn a_workflow_helper_its_run_journal_ended_is_not_alive() {
        let fixture = PrefixFixture::new();
        fixture.write_child("tool_use");
        let journal = |rows: &[(&str, &str)]| {
            let text: String = rows.iter().map(|(kind, id)| format!("{}\n", json!({"type": kind, "agentId": id, "key": "k"}))).collect();
            fs::write(fixture.flow.join("journal.jsonl"), text).unwrap();
        };
        journal(&[("launched", ""), ("started", "worker"), ("started", "other"), ("result", "other")]);
        let live = fixture.work_and_count();
        for end in ["result", "failed"] {
            fixture.census.borrow_mut().settled.clear();
            journal(&[("launched", ""), ("started", "worker"), (end, "worker")]);
            assert_eq!((live, fixture.work_and_count()), ((Some(1), Some(1)), (Some(0), Some(0))), "{end}");
        }
    }

    // danger: stuck: a Workflow helper that keeps writing turns after an earlier journal result/failed row was marked dead forever.
    /// When the helper's transcript is newer than the Workflow journal (past META_SLACK_S), the helper is still alive.
    #[test]
    fn a_workflow_helper_written_after_its_journal_result_stays_alive() {
        let fixture = PrefixFixture::new();
        let jpath = fixture.flow.join("journal.jsonl");
        let text = format!("{}\n{}\n", json!({"type": "started", "agentId": "worker"}), json!({"type": "result", "agentId": "worker"}));
        fs::write(&jpath, text).unwrap();
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(30);
        fs::OpenOptions::new().write(true).open(&jpath).unwrap().set_modified(old).unwrap();
        fixture.write_child("tool_use");
        assert_eq!(fixture.work_and_count(), (Some(1), Some(1)), "transcript newer than journal must stay alive");
    }

    #[test]
    fn prefix_settle_counts_live_workflow_and_releases_when_completed() {
        let fixture = PrefixFixture::new();
        assert_eq!(fixture.work_and_count(), (Some(0), Some(0)), "empty is a clean settle control");
        fixture.write_child("tool_use");
        let live = fixture.work_and_count();
        fixture.write_child("end_turn");
        assert_eq!((live, fixture.work_and_count()), ((Some(1), Some(1)), (Some(0), Some(0))), "live work is named, not UNKNOWN");
    }

    #[test]
    fn prefix_settle_holds_unread_workflow_entry_and_directory() {
        let fixture = PrefixFixture::new();
        let child = fixture.flow.join("agent-worker.jsonl");
        // A dangling entry and a non-listable directory path work even under privileged test runners.
        std::os::unix::fs::symlink(fixture.flow.join("missing"), &child).unwrap();
        let unread_entry = fixture.work_and_count();
        let workflows = fixture.flow.parent().unwrap();
        fs::remove_dir_all(workflows).unwrap();
        fs::write(workflows, b"not a directory").unwrap();
        assert_eq!((unread_entry, fixture.work_and_count()), ((None, None), (None, None)));
    }

    fn plant_pid(proc: &Path, pid: i64, argv: &[&str]) {
        let dir = proc.join(pid.to_string());
        fs::create_dir_all(&dir).unwrap();
        let mut cmd = Vec::new();
        for (i, word) in argv.iter().enumerate() {
            if i > 0 {
                cmd.push(0);
            }
            cmd.extend(word.bytes());
        }
        cmd.push(0);
        fs::write(dir.join("cmdline"), cmd).unwrap();
        fs::write(dir.join("stat"), format!("{pid} (bash) S{} 1\n", " 0".repeat(18))).unwrap();
    }

    #[test]
    fn a_wrapped_waiter_does_not_hold_a_fold_prefix_and_other_wrapped_work_does() {
        let fixture = PrefixFixture::new();
        let sid = fixture.folded.file_stem().unwrap().to_string_lossy().into_owned();
        let script = "/g/.state/hooks/.state/hub-cost/scripts/call_9f3a01.sh";
        plant_pid(&fixture.proc, 7, &["bash", script, "fleet chat wait --seat alice"]);
        let mut shells = BTreeMap::new();
        shells.insert("sh1".to_owned(), Shell { pids: vec![7], started: None, ..Shell::default() });
        let mut holders = BTreeMap::new();
        holders.insert(sid, shells);
        fixture.census.borrow_mut().procs = Some((Instant::now(), Arc::new(holders)));
        assert_eq!(fixture.work_and_count().1, Some(0), "a wrapped fleet chat wait is the seat's waiter, so the prefix settles");
        plant_pid(&fixture.proc, 7, &["bash", script, "fab gate --join job_1"]);
        assert_eq!(fixture.work_and_count().1, Some(1), "a wrapped command that is not a waiter still holds the prefix");
    }

    #[test]
    fn a_missing_registry_file_is_recovered_from_resume_and_the_config_home() {
        let root = temp_dir("resume-harness");
        let sid = "11111111-2222-4333-8444-555555555555";
        let sess = root.join("projects/p").join(sid);
        fs::create_dir_all(&sess).unwrap();
        fs::create_dir_all(root.join("sessions")).unwrap();
        let proc = root.join("proc");
        fs::create_dir_all(&proc).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        let home = root.to_string_lossy().into_owned();
        plant_pid(&proc, 7, &["claude", "--resume", sid]);
        let mut env = format!("CLAUDE_CONFIG_DIR={home}");
        env.push('\0');
        fs::write(proc.join("7/environ"), env.as_bytes()).unwrap();
        let got = live_harnesses(&sess, &proc).unwrap();
        assert_eq!(got, vec![(7, 1700000000.0 + 0.01)]);
        fs::write(proc.join("7/environ"), b"CLAUDE_CONFIG_DIR=/other\0").unwrap();
        assert_eq!(live_harnesses(&sess, &proc).unwrap(), Vec::<(i64, f64)>::new());
        // The harness still holds it.
        let other = root.join("profile-home");
        fs::create_dir_all(&other).unwrap();
        std::os::unix::fs::symlink(root.join("projects"), other.join("projects")).unwrap();
        fs::write(proc.join("7/environ"), format!("CLAUDE_CONFIG_DIR={}\0", other.display())).unwrap();
        assert_eq!(live_harnesses(&sess, &proc).unwrap(), vec![(7, 1700000000.0 + 0.01)], "a home sharing this projects folder holds it");
        assert_eq!(harness_started(&sess, &proc), Some(1700000000.0 + 0.01));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn prefix_settle_requires_workflow_qualified_stop_id() {
        let fixture = PrefixFixture::new();
        fixture.write_child("tool_use");
        fixture.write_notice("worker");
        let other_id = fixture.work_and_count();
        fixture.write_notice("run-42/worker");
        assert_eq!((other_id, fixture.work_and_count()), ((Some(1), Some(1)), (Some(0), Some(0))));
    }

    fn mkfifo(path: &Path) {
        let st = std::process::Command::new("mkfifo").arg(path).status().expect("mkfifo");
        assert!(st.success(), "mkfifo {} failed: {st}", path.display());
    }

    fn bounded<T: Send + 'static>(fifo: &Path, f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        match rx.recv_timeout(std::time::Duration::from_secs(2)) {
            Ok(v) => v,
            Err(_) => {
                let p = fifo.to_path_buf();
                std::thread::spawn(move || {
                    let _ = fs::OpenOptions::new().write(true).open(p);
                });
                panic!("operation blocked on FIFO {} for >2s", fifo.display());
            }
        }
    }

    fn running_rec() -> String {
        json!({
            "type": "assistant",
            "timestamp": "2026-12-07T10:00:00Z",
            "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}
        })
        .to_string()
    }

    #[test]
    fn symlink_and_fifo_are_refused_without_following_or_blocking() {
        use std::os::unix::fs::symlink;
        let dir = temp_dir("symfifo");
        let k = knobs();
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();

        // 1. tail() refuses symlinks and FIFOs without following or blocking.
        let ext = dir.join("external.jsonl");
        fs::write(&ext, format!("{}\n", running_rec())).unwrap();
        let link = dir.join("tail-link.jsonl");
        symlink(&ext, &link).unwrap();
        assert!(tail(&link, k.tail_bytes).is_none(), "tail must refuse symlinks");
        let fifo = dir.join("tail-fifo.jsonl");
        mkfifo(&fifo);
        let fifo_c = fifo.clone();
        assert!(bounded(&fifo, move || tail(&fifo_c, k.tail_bytes)).is_none(), "tail must refuse FIFO without blocking");

        // 2. transcripts() ignores symlinks and FIFOs without following or blocking.
        let main = dir.join("sess.jsonl");
        fs::write(&main, "{}\n").unwrap();
        let sub = dir.join("sess/subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("agent-real.jsonl"), format!("{}\n", running_rec())).unwrap();
        symlink(&ext, sub.join("agent-link.jsonl")).unwrap();
        let sub_fifo = sub.join("agent-fifo.jsonl");
        mkfifo(&sub_fifo);
        let payload = json!({"session_id": "sess", "transcript_path": main.to_string_lossy()});
        let (p_c, k_c) = (payload.clone(), k.clone());
        let rows = bounded(&sub_fifo, move || Census::default().running(&p_c, now, &k_c)).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "real regular transcript runs: {rows:?}");
        assert!(!rows.contains_key("link"), "symlink transcript must not be followed: {rows:?}");
        assert!(!rows.contains_key("fifo"), "FIFO transcript must not be listed: {rows:?}");
        let _ = fs::remove_file(&sub_fifo);
        let _ = fs::remove_file(sub.join("agent-link.jsonl"));

        // 3. stop_ts() refuses symlink and FIFO parent transcripts without following or blocking.
        let stop_target = dir.join("stop-target.jsonl");
        let stop_line = json!({
            "type": "user",
            "timestamp": "2026-12-07T10:05:00Z",
            "message": {"content": format!("{NOTE}<task-id>real</task-id><status>completed</status>")}
        });
        fs::write(&stop_target, format!("{stop_line}\n")).unwrap();
        fs::remove_file(&main).unwrap();
        symlink(&stop_target, &main).unwrap();
        let rows = Census::default().running(&payload, now, &k).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "stop_ts must not follow parent symlink: {rows:?}");
        fs::remove_file(&main).unwrap();
        mkfifo(&main);
        let (p_c, k_c) = (payload.clone(), k.clone());
        let rows = bounded(&main, move || Census::default().running(&p_c, now, &k_c)).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "stop_ts must not block on parent FIFO: {rows:?}");
        fs::remove_file(&main).unwrap();
        fs::write(&main, "{}\n").unwrap();

        // 4. finished_record() refuses symlink and FIFO .meta.json without following or blocking.
        let meta_target = dir.join("meta-target.json");
        fs::write(&meta_target, r#"{"finished": true}"#).unwrap();
        let meta = sub.join("agent-real.meta.json");
        symlink(&meta_target, &meta).unwrap();
        let rows = Census::default().running(&payload, now, &k).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "finished_record must not follow meta symlink: {rows:?}");
        fs::remove_file(&meta).unwrap();
        mkfifo(&meta);
        let (p_c, k_c) = (payload.clone(), k.clone());
        let rows = bounded(&meta, move || Census::default().running(&p_c, now, &k_c)).unwrap();
        assert_eq!(rows.get("real"), Some(&Some(true)), "finished_record must not block on meta FIFO: {rows:?}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn interleaved_warm_and_fresh_children_reuse_wider_scan_without_reloading() {
        use std::io::Write;
        let dir = temp_dir("scanreuse");
        let main = dir.join("sess.jsonl");
        let line = format!(
            "{}\n",
            json!({"type": "user", "timestamp": "2026-12-07T10:00:00Z", "message": {"content": "p".repeat(1000)}})
        );
        {
            let mut f = fs::File::create(&main).unwrap();
            for _ in 0..(4 << 20) / line.len() {
                f.write_all(line.as_bytes()).unwrap();
            }
        }
        let k = knobs();
        let mut census = Census::default();
        for id in ["w1", "w2", "w3"] {
            assert!(census.stop_ts(&main, id, &k).is_none());
        }
        let append = format!(
            "{}\n",
            json!({"type": "assistant", "timestamp": "2026-12-07T10:01:00Z", "message": {"content": "q".repeat(4000)}})
        );
        fs::OpenOptions::new().append(true).open(&main).unwrap().write_all(append.as_bytes()).unwrap();

        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for id in ["w1", "f1", "w2", "f2", "w3", "f3"] {
            assert!(census.stop_ts(&main, id, &k).is_none());
        }
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(
            read < 6 << 20,
            "interleaved warm/fresh children must load the 4 MiB parent once, then only what it gained (read {read} bytes)"
        );
        let after = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert!(census.stop_ts(&main, "w4", &k).is_none());
        let tail_read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(after);
        assert!(
            tail_read < 16 * 1024,
            "the shared stop index has read the parent to its end (extra read {tail_read} B)"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn lanes_preserve_the_live_fold_and_attach_shells_to_their_ended_owner_once() {
        let dir = temp_dir("lane-holders");
        let subs = dir.join("sess/subagents");
        fs::create_dir_all(&subs).unwrap();
        let main = dir.join("sess.jsonl");
        // An end_turn with outstanding starts is parked, not ended, until the parent sees completion.
        let stop = json!({"type":"user", "timestamp":"2026-12-13T10:05:00Z", "message":{
            "content":"<task-notification><task-id>child</task-id><status>completed</status><result>ok</result></task-notification>"}});
        fs::write(&main, format!("{stop}\n")).unwrap();
        let start = |id| json!({"type":"user", "toolUseResult":{"backgroundTaskId":id},
                               "message":{"content":[{"type":"tool_result"}]}});
        let done = json!({"type":"assistant", "timestamp":"2026-12-13T09:50:00Z",
                          "message":{"role":"assistant", "stop_reason":"end_turn", "content":[{"type":"text", "text":"done"}]}});
        fs::write(subs.join("agent-child.jsonl"), format!("{}\n{}\n{done}\n", start("b1"), start("b2"))).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let live = ["b1", "b2", "own"].into_iter().map(|id| (id.to_owned(), Shell { pids: vec![7], started: Some(now - 1000.0), ..Shell::default() })).collect();
        let mut census = Census {
            procs: Some((Instant::now(), Arc::new(BTreeMap::from([("sess".to_owned(), live)])))),
            ..Census::default()
        };
        let mut k = knobs();
        k.shell_snapshot_s = 60.0;
        let got = census.lanes(&json!({"session_id":"sess", "transcript_path":main}), now, &k);
        assert_eq!(got["shells"].as_array().unwrap().len(), 3, "{got}");
        assert_eq!(got["rows"][0]["running"], false, "{got}");
        assert_eq!(got["live"]["live"], 1, "{got}");
        assert_eq!(got["rows"][0]["shells"], json!(["b1", "b2"]), "{got}");
        let rows = [got["rows"][0].as_object().unwrap().clone()];
        let total = fleetd_tasks::lane_ledger::running_total(&rows, Some(&Default::default()));
        assert_eq!(got["live"]["live"], total, "{got}");
        let _ = fs::remove_dir_all(&dir);
    }

    /// Six shells met one count at a time read three 2 MiB transcripts once between them, and a start the transcript
    /// gains later is read alone.
    #[test]
    fn shells_met_one_count_at_a_time_read_each_transcript_once() {
        use std::io::Write;
        let dir = temp_dir("startindex");
        let sess = dir.join("sess");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-12T22:00:00Z", "pad": "a".repeat(4000)}));
        for t in ["t1", "t2", "t3"] {
            let mut f = fs::File::create(subs.join(format!("agent-{t}.jsonl"))).unwrap();
            for _ in 0..(2 << 20) / pad.len() {
                f.write_all(pad.as_bytes()).unwrap();
            }
        }
        let mut k = knobs();
        k.shell_search_max = 8;
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let live = |id: &str| BTreeMap::from([(id.to_owned(), Shell { pids: vec![1], started: Some(now - 1000.0), ..Shell::default() })]);
        let mut census = Census::default();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for id in ["b1", "b2", "b3", "b4", "b5", "b6"] {
            let (owners, unproven) = census.shell_owners(&sess, &live(id), now, None, &k).unwrap_or_else(|_| panic!("{id} searched"));
            assert!(unproven.is_empty() && owners[id] == Some(PathBuf::new()), "{id}: no transcript started it, so it is the session's own: {owners:?}");
        }
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(read < 8 << 20, "six shells read the three 2 MiB transcripts {:.1} times ({read} bytes)", read as f64 / f64::from(6u32 << 20));
        // The control: a start one transcript gains is found, from the bytes it gained alone.
        let start = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b7"}, "message": {"content": [{"type": "tool_result"}]}});
        fs::OpenOptions::new().append(true).open(subs.join("agent-t2.jsonl")).unwrap().write_all(format!("{start}\n").as_bytes()).unwrap();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (owners, _) = census.shell_owners(&sess, &live("b7"), now, None, &k).unwrap_or_else(|_| panic!("b7 searched"));
        assert_eq!(owners["b7"], Some(subs.join("agent-t2.jsonl")), "b7's start is read");
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(read < 256 << 10, "a start a transcript gains is read alone, not the transcripts again ({read} bytes)");
        let _ = fs::remove_dir_all(&dir);
    }

    /// A room whose path is a PREFIX of another's must not be claimed by it: `fleet-demofc-glm-2` is a room of its own. A helper
    /// of `seat` whose open command names `fleet-demofc-glm-2`'s path is asked for the room `fleet-demofc-glm`: the room at the END of
    /// its path is the one answered, so the other room's pid is named as nobody's rather than as this helper's.
    #[test]
    fn a_room_of_its_own_is_not_named_as_a_shorter_room_it_starts_like() {
        let dir = temp_dir("roomend");
        let sess = dir.join("seat-room");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        // A running helper of the asker: its tail reads running, and its one open call names the longer room's path.
        let call = json!({"type": "assistant", "timestamp": "2026-12-23T19:00:00Z", "message": {"stop_reason": "tool_use",
            "content": [{"type": "tool_use", "id": "t1", "name": "Bash", "input": {"command": "tail -f <seat-root>/rooms/seat-room-2/chat.jsonl"}}]}});
        fs::write(subs.join("agent-h1.jsonl"), format!("{call}\n")).unwrap();
        let payload = json!({"transcript_path": with_ext(&sess, "jsonl").to_string_lossy(), "session_id": "seat-room"});
        let mut census = Census::default();
        let seats = [("seat-room".to_owned(), payload)];
        let k = knobs();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        // The pid is no task of any counted session, so the ask falls to the mention rules and only a room at the END of
        // its path may answer. The control proves the rule really ran: asked for `seat-room-2`, the whole end of the path,
        // the same helper is named.
        let pid = std::process::id() as i64;
        assert_eq!(census.name_pid(&seats, "seat-room", pid, "<seat-root>/rooms/seat-room/chat.jsonl", now, &k), None,
            "seat-room-2 is a room of its own, and a helper naming it does not own this pid");
        assert!(census.name_pid(&seats, "seat-room", pid, "<seat-root>/rooms/seat-room-2/chat.jsonl", now, &k).is_some(),
            "the control: the helper's open command names seat-room-2's path whole at its end");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_shell_whose_search_read_whole_does_not_read_the_sessions_own_transcript() {
        use std::io::Write;
        let dir = temp_dir("parentwindow");
        let sess = dir.join("sess");
        // The session's own transcript, big enough that one read of it is the whole difference the cure makes.
        let parent = with_ext(&sess, "jsonl");
        let pad = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-15T14:00:00Z", "pad": "a".repeat(4000)}));
        let mut f = fs::File::create(&parent).unwrap();
        for _ in 0..((2 << 20) / pad.len()) {
            f.write_all(pad.as_bytes()).unwrap();
        }
        drop(f);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        // No subagents folder: every_transcript lists none, so the search is whole. The shell is old.
        let live = BTreeMap::from([("b1".to_owned(), Shell { pids: vec![1], started: Some(now - 1000.0), ..Shell::default() })]);
        let mut census = Census::default();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (owners, unproven) = census.shell_owners(&sess, &live, now, None, &knobs()).unwrap_or_else(|_| panic!("searched"));
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(unproven.is_empty(), "no agent transcript to miss");
        assert_eq!(owners["b1"], Some(PathBuf::new()), "an old shell whose search read whole is the session's own by age");
        assert!(read < 256 << 10, "the session's own transcript must not be read for a shell the age proof already settles (read {read} bytes)");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_young_shell_still_asks_the_sessions_transcript_and_is_attributed_at_once() {
        use std::io::Write;
        let dir = temp_dir("parentyoung");
        let sess = dir.join("sess");
        // The session's own transcript holds the shell's start, as the harness writes it when the call returns.
        let parent = with_ext(&sess, "jsonl");
        let start = json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b1"}, "message": {"content": [{"type": "tool_result"}]}});
        fs::File::create(&parent).unwrap().write_all(format!("{start}\n").as_bytes()).unwrap();
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        // Young: started 10 s ago, under YOUNG_S. No agent transcripts.
        let live = BTreeMap::from([("b1".to_owned(), Shell { pids: vec![1], started: Some(now - 10.0), ..Shell::default() })]);
        let mut census = Census::default();
        let (owners, unproven) = census.shell_owners(&sess, &live, now, None, &knobs()).unwrap_or_else(|_| panic!("searched"));
        assert!(unproven.is_empty());
        // The age proof cannot fire for a young shell, so this owner can only come from the session's own transcript.
        assert_eq!(owners["b1"], Some(PathBuf::new()), "a young shell the session's own transcript started is attributed to it at once");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shell_owner_memo_holds_at_most_its_setting_and_every_owner_reads_right() {
        let dir = temp_dir("shellmemo");
        let sess = dir.join("sess");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let transcript = |i: usize| subs.join(format!("agent-t{i}.jsonl"));
        for i in 1..=6 {
            let start = json!({"type": "user", "toolUseResult": {"backgroundTaskId": format!("b{i}")}, "message": {"content": [{"type": "tool_result"}]}});
            fs::write(transcript(i), format!("{start}\n")).unwrap();
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs_f64();
        let live = |ids: std::ops::RangeInclusive<usize>| -> BTreeMap<String, Shell> {
            ids.map(|i| (format!("b{i}"), Shell { pids: vec![1], started: Some(now - 1000.0), ..Shell::default() })).collect()
        };
        let read = |census: &mut Census, ids: std::ops::RangeInclusive<usize>, k: &Knobs| {
            let (owners, unproven) = census.shell_owners(&sess, &live(ids.clone()), now, None, k).unwrap_or_else(|_| panic!("{ids:?} searched"));
            assert!(unproven.is_empty(), "{unproven:?}");
            let want: BTreeMap<String, Option<PathBuf>> = ids.map(|i| (format!("b{i}"), Some(transcript(i)))).collect();
            assert_eq!(owners, want, "each shell's owner is the transcript that started it");
        };
        let Value::Object(two) = json!({"subagent_cap.shell_memo_max": 2}) else { unreachable!() };
        let two = Knobs::of(&Settings::from_doc(two));
        let mut census = Census::default();
        for i in (1..=5).chain(1..=5) {
            read(&mut census, i..=i, &two);
            assert!(census.owners.len() <= 2, "the owner memo holds {} rows past its bound of 2", census.owners.len());
            assert!(census.starts.len() <= 2, "{} start indexes are held past the bound of 2", census.starts.len());
        }
        read(&mut census, 1..=5, &two);
        assert_eq!((census.owners.len(), census.starts.len()), (2, 2), "one count of five shells fills both tables to the bound");
        // The control: the shipped bound holds them all, and a bound lowered under a full memo is kept at the next row.
        let mut wide = Census::default();
        read(&mut wide, 1..=5, &knobs());
        assert_eq!(wide.owners.len(), 5);
        read(&mut wide, 6..=6, &two);
        assert!(wide.owners.len() <= 2 && wide.starts.len() <= 2, "{} owners, {} start indexes", wide.owners.len(), wide.starts.len());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_shell_memo_bound_ships_at_4096() {
        let shipped: Value = serde_json::from_str(fleetd_infra::tree_text!(include_str!("../../fleetd-store/src/settings/shipped_fleet.json"))).unwrap();
        let row = &shipped["keys"]["subagent_cap.shell_memo_max"];
        assert_eq!((&row["type"], &row["default"], &row["min"], &row["max"]), (&json!("int"), &json!(4096), &json!(1), &json!(1_000_000)));
        assert_eq!(Settings::empty().get("subagent_cap.shell_memo_max"), json!(4096), "the planner's own default is the shipped one");
        assert_eq!(knobs().shell_memo_max, 4096);
    }

    /// Eight children a parent spawned one after another, each first met by its own walk (`agent_alive`), read the
    /// parent's window once between them, and the parent's later growth once.
    #[test]
    fn children_met_one_walk_at_a_time_read_the_parents_window_once() {
        use std::io::Write;
        let dir = temp_dir("stopindex");
        let main = dir.join("sess.jsonl");
        let subs = dir.join("sess").join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-12T19:00:00Z", "pad": "a".repeat(4000)}));
        {
            let mut f = fs::File::create(&main).unwrap();
            for _ in 0..(8 << 20) / pad.len() {
                f.write_all(pad.as_bytes()).unwrap();
            }
        }
        let running_child = "{\"type\":\"assistant\",\"timestamp\":\"2026-12-12T19:01:00Z\",\"message\":{\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\"}]}}\n";
        let mut k = knobs();
        k.notify_window_bytes = 4 << 20;
        k.stop_statuses = vec!["completed".to_owned()];
        let mut census = Census::default();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 0..8 {
            let id = format!("c{i}");
            fs::write(subs.join(format!("agent-{id}.jsonl")), running_child).unwrap();
            let line = format!("{}\n", json!({"type": "assistant", "timestamp": "2026-12-12T19:02:00Z", "pad": format!("spawned {id}")}));
            fs::OpenOptions::new().append(true).open(&main).unwrap().write_all(line.as_bytes()).unwrap();
            assert_eq!(census.agent_alive(&main, Some(&id), &k), Some(true), "{id} runs: its parent recorded no stop");
        }
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(read < 6 << 20, "eight children met one walk at a time read the 4 MiB window {:.1} times ({read} bytes)", read as f64 / f64::from(4u32 << 20));
        // The control: a stop the parent records for one of them is found, from the bytes the parent gained alone.
        let stop = json!({"type": "user", "timestamp": "2026-12-12T19:03:00Z",
                          "message": {"content": format!("{NOTE}<task-id>c3</task-id><status>completed</status>")}});
        fs::OpenOptions::new().append(true).open(&main).unwrap().write_all(format!("{stop}\n").as_bytes()).unwrap();
        let before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(census.agent_alive(&main, Some("c3"), &k), Some(false), "c3's stop is read");
        assert_eq!(census.agent_alive(&main, Some("c4"), &k), Some(true), "c4 still runs");
        // A message wakes the finished one only: not the one that runs, and not an address that is no helper's.
        let mut wakes = |to: &str| census.resumes(&json!({"transcript_path": main, "tool_input": {"to": to}}), &k);
        assert_eq!([wakes("c3"), wakes("c4"), wakes("main")], [true, false, false]);
        let read = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(before);
        assert!(read < 256 << 10, "a stop appended to the parent is read alone, not the window again ({read} bytes)");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn r6_census_stop_scan_reuses_superset_window_across_mixed_children() {
        use std::io::Write;
        use std::time::{SystemTime, UNIX_EPOCH};

        let thread_rchar = || -> u64 {
            let io = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
            io.lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .expect("rchar line")
                .trim()
                .parse()
                .expect("parse rchar")
        };

        let root = std::env::temp_dir().join(format!(
            "fleet-census-r6-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-r6");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();

        // Build a 4 MiB parent transcript so notify_window_bytes (2 MiB) is a large window.
        let parent = root.join("sess-r6.jsonl");
        {
            let mut f = fs::File::create(&parent).unwrap();
            let mut line = json!({
                "type": "assistant",
                "timestamp": "2026-12-08T00:00:00Z",
                "pad": "a".repeat(4000),
            })
            .to_string();
            line.push('\n');
            for _ in 0..1024 {
                f.write_all(line.as_bytes()).unwrap();
            }
        }
        let running_child = "{\"type\":\"assistant\",\"timestamp\":\"2026-12-08T00:01:00Z\",\"message\":{\"stop_reason\":\"tool_use\",\"content\":[{\"type\":\"tool_use\"}]}}\n";
        for i in (0..8).step_by(2) {
            fs::write(subs.join(format!("agent-c{i}.jsonl")), running_child).unwrap();
        }

        let mut k = knobs();
        k.notify_window_bytes = 2 << 20; // 2 MiB window
        k.shell_snapshot_s = 60.0;
        let payload = json!({
            "session_id": "sess-r6",
            "transcript_path": parent.to_string_lossy(),
        });
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let mut census = Census::default();
        // Warm /proc snapshot and seed cursors for even children (c0, c2, c4, c6).
        let first = census.live(&payload, None, now, &k);
        assert_eq!(first["live"], json!(4), "{first}");

        // Append 1 new line to parent so even children (c0, c2) have cursors 1 line behind EOF,
        // while odd children (c1, c3) are fresh (need the full 2 MiB notify window).
        {
            let mut f = fs::OpenOptions::new().append(true).open(&parent).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"timestamp\":\"2026-12-08T00:02:00Z\",\"pad\":\"tail\"}\n").unwrap();
        }
        for i in (1..8).step_by(2) {
            fs::write(subs.join(format!("agent-c{i}.jsonl")), running_child).unwrap();
        }

        // Interleave fresh (2 MiB window) and cursor-warmed (tail-only) children in one walk, PLUS
        // a 1-line append to the parent mid-walk: must load the 2 MiB parent window AT MOST ONCE.
        let rchar_before = thread_rchar();
        let _ = census.is_running(&sess, "c1", &subs.join("agent-c1.jsonl"), None, &k);
        let _ = census.is_running(&sess, "c0", &subs.join("agent-c0.jsonl"), None, &k);
        let _ = census.is_running(&sess, "c3", &subs.join("agent-c3.jsonl"), None, &k);
        let _ = census.is_running(&sess, "c2", &subs.join("agent-c2.jsonl"), None, &k);
        {
            let mut f = fs::OpenOptions::new().append(true).open(&parent).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"timestamp\":\"2026-12-08T00:03:00Z\",\"pad\":\"midwalk\"}\n").unwrap();
        }
        let _ = census.is_running(&sess, "c5", &subs.join("agent-c5.jsonl"), None, &k);
        let rchar_delta = thread_rchar().saturating_sub(rchar_before);
        assert!(
            rchar_delta < 2_800_000,
            "mixed + mid-walk-growing children read {rchar_delta} bytes (notify_window=2 MiB); scan cache thrashed"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn r6_codex_6378_same_length_inplace_rewrite_invalidates_scan_while_unchanged_reuses() {
        use std::io::Write;
        use std::time::{Duration, SystemTime, UNIX_EPOCH};

        let thread_rchar = || -> u64 {
            let io = fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
            io.lines()
                .find_map(|l| l.strip_prefix("rchar:"))
                .expect("rchar line")
                .trim()
                .parse()
                .expect("parse rchar")
        };

        let root = std::env::temp_dir().join(format!(
            "fleet-census-r6-6378-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();

        let parent = root.join("sess-6378.jsonl");
        let stop_prefix = "{\"type\":\"user\",\"timestamp\":\"2026-12-08T00:05:00Z\",\"message\":{\"content\":\"<task-notification><task-id>c2</task-id><status>completed</status></task-notification>\"},\"pad\":\"";
        let stop_line = format!("{stop_prefix}{}\"}}\n", "z".repeat(40));
        let init_prefix = "{\"type\":\"assistant\",\"timestamp\":\"2026-12-08T00:00:00Z\",\"pad\":\"";
        let init_pad = stop_line.len() - init_prefix.len() - 3; // "\"}\n"
        let init_line = format!("{init_prefix}{}\"}}\n", "p".repeat(init_pad));
        assert_eq!(init_line.len(), stop_line.len());

        let last_offset: u64;
        {
            let mut f = fs::File::create(&parent).unwrap();
            let mut pad_line = json!({
                "type": "assistant",
                "timestamp": "2026-12-08T00:00:00Z",
                "pad": "a".repeat(4000),
            })
            .to_string();
            pad_line.push('\n');
            for _ in 0..256 {
                f.write_all(pad_line.as_bytes()).unwrap();
            }
            last_offset = f.stream_position().unwrap();
            f.write_all(init_line.as_bytes()).unwrap();
        }
        let st_before = fs::metadata(&parent).unwrap();

        let mut k = knobs();
        k.notify_window_bytes = 2 << 20;
        k.notify_scan_max = 16;
        k.stop_statuses = vec!["completed".to_owned()];

        let mut census = Census::default();
        assert_eq!(census.stop_ts(&parent, "c1", &k), None);

        // Unchanged file (same full stamp): must reuse the cached superset window.
        let rchar_before = thread_rchar();
        assert_eq!(census.stop_ts(&parent, "c3", &k), None);
        let unchanged_rchar = thread_rchar().saturating_sub(rchar_before);
        assert!(
            unchanged_rchar < 64_000,
            "unchanged same-stamp read must reuse cached scan window, read {unchanged_rchar} bytes"
        );

        // In-place same-length rewrite on the same inode with a new mtime/stamp:
        // must NOT reuse the stale cached window.
        {
            let mut f = fs::OpenOptions::new().write(true).open(&parent).unwrap();
            f.seek(SeekFrom::Start(last_offset)).unwrap();
            f.write_all(stop_line.as_bytes()).unwrap();
            f.set_modified(SystemTime::now() + Duration::from_secs(10)).unwrap();
        }
        let st_after = fs::metadata(&parent).unwrap();
        assert_eq!(st_before.dev(), st_after.dev());
        assert_eq!(st_before.ino(), st_after.ino());
        assert_eq!(st_before.len(), st_after.len());
        assert_ne!(file_stamp(&st_before), file_stamp(&st_after));

        let found = census.stop_ts(&parent, "c2", &k);
        let _ = fs::remove_dir_all(&root);
        assert_eq!(
            found.as_deref(),
            Some("2026-12-08T00:05:00Z"),
            "same-length in-place rewrite with changed stamp must invalidate cached scan window"
        );
    }

    #[test]
    fn audit16_session_dir_rejects_traversal_and_absolute_session_id() {
        let abs = session_dir(&json!({"transcript_path": "/tmp/h/s.jsonl", "session_id": "/etc"}));
        assert_ne!(abs.as_deref(), Some(Path::new("/etc")), "absolute session_id must not replace parent dir");
        let trav = session_dir(&json!({"transcript_path": "/tmp/h/s.jsonl", "session_id": "../../etc"}));
        assert_ne!(
            trav.as_deref(),
            Some(Path::new("/tmp/h/../../etc")),
            "traversal session_id must not escape parent dir"
        );
    }

    #[test]
    fn a_fifo_or_link_named_like_a_transcript_never_hangs_or_ends_the_census() {
        let dir = temp_dir("fifo-subagents");
        let sub = dir.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("agent-real.jsonl"), b"{}\n").unwrap();
        mkfifo(&sub.join("agent-fifo.jsonl"));
        std::os::unix::fs::symlink(dir.join("nowhere.jsonl"), sub.join("agent-dangling.jsonl")).unwrap();
        let got = every_transcript(&dir).expect("one dangling link does not end the enumeration");
        let names: Vec<String> = got.iter().map(|(p, _, _)| p.file_name().unwrap().to_string_lossy().into_owned()).collect();
        assert_eq!(names, vec!["agent-real.jsonl".to_owned()], "only the regular transcript is one");
        let fifo = sub.join("agent-fifo.jsonl");
        assert_eq!(unread_harness(fifo.to_str().unwrap()), None, "a FIFO is not read (and does not block)");
        assert_eq!(Census::default().shell_started(&fifo, u64::MAX, "bash", MEMO_MAX), None, "a FIFO is unread input, never searched");
        assert_eq!(Census::default().shell_started(&sub.join("agent-real.jsonl"), u64::MAX, "bash", MEMO_MAX), Some(false), "the control: a regular file is searched");
        let _ = fs::remove_dir_all(&dir);
    }

    /// The census read every one of those as live or unread. Here the same shape reads no work, and a real live
    /// subagent still refuses by name, as one of the fold's calls and as the prefix census's first item.
    #[test]
    fn a_folded_seat_whose_work_all_ended_relaunches_and_a_live_subagent_still_refuses_by_name() {
        use fleetd_seats::foldswitch::{Censuses, Running};
        use std::io::Write;
        let root = temp_dir("example-org-shape");
        let home = root.join("home");
        let own = "3f3444ad-e60f-4dd8-8451-d878e72a8718";
        let sources: Vec<String> = (0..9).map(|i| format!("dea006cd-cb19-4731-ae8d-0696679{i:05}")).collect();
        let folder = home.join("projects/-w-example-org");
        let subs = folder.join(own).join("subagents");
        fs::create_dir_all(&subs).unwrap();
        for sid in &sources {
            fs::create_dir_all(folder.join(sid).join("subagents")).unwrap();
        }
        let proc = root.join("proc");
        let plant = |pid: i64, argv: &[&str]| {
            let dir = proc.join(pid.to_string());
            fs::create_dir_all(dir.join("task")).unwrap();
            fs::write(dir.join("cmdline"), argv.iter().map(|w| format!("{w}\0")).collect::<String>()).unwrap();
            fs::write(dir.join("stat"), format!("{pid} (bash) S{} 99\n", " 0".repeat(18))).unwrap();
        };
        plant(42, &["claude", "--resume", own]);
        fs::create_dir_all(home.join("sessions")).unwrap();
        let started_ms = 1_796_843_373_858.0;
        fs::write(home.join("sessions/42.json"), json!({"sessionId": own, "pid": 42, "procStart": "99", "startedAt": started_ms}).to_string()).unwrap();
        // The seat's own waiter, wrapped as the hub's cost hook wraps it, and a source session's orphan shell.
        plant(2132826, &["/bin/bash", "-c", "source /h/shell-snapshots/snapshot-bash-1.sh 2>/dev/null || true && eval 'fleet chat wait --seat example-org-inc-claude'"]);
        plant(2132827, &["bash", "/g/.state/hooks/.state/hub-cost/scripts/repl_6dbf942e.sh", "fleet", "chat", "wait", "--seat", "example-org-inc-claude"]);
        plant(2132829, &["fleet", "chat", "wait", "--seat", "example-org-inc-claude"]);
        plant(77, &["bash", "-c", "fab tail gate-host-a job_d2d4feef4e22727e0b8045d2"]);
        let shell = |pids: Vec<i64>| BTreeMap::from([("b".to_owned(), Shell { pids, started: None, ..Shell::default() })]);
        let holders: Holders = BTreeMap::from([(own.to_owned(), shell(vec![2132826, 2132827, 2132829])), (sources[0].clone(), shell(vec![77]))]);

        let line = |v: Value| format!("{v}\n");
        let early = "2026-12-09T10:00:00Z";
        let at = |n: usize| format!("2026-12-11T{:02}:{:02}:00Z", n / 60, n % 60);
        let launch = |id: &str, ts: &str, name: &str, input: Value, result: Value| {
            line(json!({"timestamp": ts, "type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
                + &line(json!({"timestamp": ts, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": result}))
        };
        let notice = |id: &str, ts: &str| line(json!({"timestamp": ts, "type": "queue-operation", "content":
            format!("<task-notification><task-id>{id}</task-id><status>completed</status><summary>done</summary></task-notification>")}));
        let lost = |id: &str| line(json!({"type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": null}));
        let prefix = line(json!({"type": "user", "message": {"content": format!("[folded 1408 tool calls, source lines 1-1408 of {}]", sources[0])}}))
            + &lost("toolu_lost_1") + &lost("toolu_lost_2") + &lost("toolu_lost_3");
        let mut body = prefix.clone();
        body += &launch("toolu_beacons", early, "Bash", json!({"command": "fleet beacons --seat example-org-inc-claude", "run_in_background": true}), json!({"backgroundTaskId": "bho0rkt42"}));
        body += &launch("toolu_tail", early, "Bash", json!({"command": "fab tail gate-host-a job_d2d4feef4e22727e0b8045d2 2>&1 | tail -25", "run_in_background": true}), json!({"backgroundTaskId": "bu5xys31q"}));
        body += &launch("toolu_old_agent", early, "Agent", json!({"description": "old lane"}), json!({"isAsync": true, "agentId": "a52c6b7fb669567b5"}));
        body += &notice("a52c6b7fb669567b5", "2026-12-09T11:00:00Z");
        body += &launch("toolu_waiter", &at(0), "Bash", json!({"command": "fleet chat wait --seat example-org-inc-claude", "run_in_background": true}), json!({"backgroundTaskId": "bwait"}));
        let child = |id: &str, ts: &str| {
            fs::write(subs.join(format!("agent-{id}.jsonl")), line(json!({"timestamp": ts, "type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}}))).unwrap();
        };
        for n in 1..=54 {
            let id = format!("a{n:016x}");
            body += &launch(&format!("toolu_{n}"), &at(n), "Agent", json!({"description": format!("lane {n}")}), json!({"isAsync": true, "agentId": id}));
            child(&id, &at(n));
            body += &notice(&id, &at(n + 1));
        }
        let transcript = folder.join(format!("{own}.jsonl"));
        let sidecar = json!({"format": "cv-rewind", "sources": sources, "lines_written": prefix.matches('\n').count()});
        fs::write(folder.join(format!("{own}.rewind.json")), sidecar.to_string()).unwrap();
        fs::write(&transcript, &body).unwrap();

        let mut k = knobs();
        k.shell_snapshot_s = f64::INFINITY;
        k.stop_statuses = vec!["completed".into()];
        let census = std::sync::Arc::new(std::sync::Mutex::new(Census { procs: Some((Instant::now(), Arc::new(holders))), ..Census::default() }));
        let (a, s, kk, ks, pp, ps) = (census.clone(), census.clone(), k.clone(), k.clone(), proc.clone(), proc.clone());
        let censuses = Censuses {
            alive: std::sync::Arc::new(move |t, agent| a.lock().unwrap().agent_alive(t, agent, &kk)),
            settle: std::sync::Arc::new(move |t, sessions| s.lock().unwrap().prefix_census(t, sessions, &ks, &pp)),
            started: std::sync::Arc::new(move |t| harness_started(&t.with_extension(""), &ps)),
        };
        assert_eq!((censuses.started)(&transcript), Some(started_ms / 1000.0), "the stand-in harness is the live one");
        let record = json!({"config_home": home.display().to_string(), "session": own});
        let ask = || fleetd_seats::relaunchqueue::live_work(record.as_object().unwrap(), None, &[], Some(&censuses), Some((&proc, &[42])), false);
        let lineage: BTreeSet<String> = sources.iter().cloned().chain([own.to_owned()]).collect();
        let settle = || census.lock().unwrap().prefix_census(&transcript, &lineage, &k, &proc);
        assert_eq!(settle(), Some(Vec::new()), "the waiter, the notified subagents and the sources' orphan shell are not live work");
        assert_eq!(fleetd_seats::foldswitch::running_background_of(&transcript, Some(&censuses)).unwrap(), Some(Vec::new()));
        assert_eq!(ask(), Ok(()), "every call of the fold ended, so the seat relaunches");

        // A real live subagent: launched by this harness, no stop notice, its transcript still mid-call.
        let live_id = "a00000000000000live";
        fs::OpenOptions::new().append(true).open(&transcript).unwrap().write_all(
            launch("toolu_live", &at(200), "Agent", json!({"description": "example-org live lane"}), json!({"isAsync": true, "agentId": live_id})).as_bytes()).unwrap();
        child(live_id, &at(201));
        let first = format!("agent {live_id} of session {own}");
        assert_eq!(settle(), Some(vec![first.clone()]));
        let got = fleetd_seats::foldswitch::running_background_of(&transcript, Some(&censuses)).unwrap().unwrap();
        let names: Vec<(&str, &str)> = got.iter().map(|r: &Running| (r.id.as_str(), r.what.as_str())).collect();
        let prefix_item = format!("1 live call(s) of the copied prefix's sessions, first {first}");
        assert_eq!(names, [("toolu_live", "example-org live lane"), ("copied-prefix", prefix_item.as_str())]);
        let refused = ask().unwrap_err();
        assert!(refused.starts_with("live background work (agent example-org live lane; copied 1 live call(s)") && refused.contains(live_id), "{refused}");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: stuck: a finished helper sent a SendMessage that never woke holds a seat's restart forever
    #[test]
    fn a_finished_helper_sent_a_message_releases_restart_unless_under_grace_or_log_moved() {
        use fleetd_infra::time::{epoch_ts_f64, now_epoch, safe_system_time};
        use fleetd_seats::foldswitch::Censuses;
        use std::io::Write;

        let root = temp_dir("send-unwoken-e2e");
        let (home, own, aid) = (root.join("home"), "4a4444ad-e60f-4dd8-8451-d878e72a8718", "aca3f1dc175d44d18");
        let folder = home.join("projects/-w-sample");
        let subs = folder.join(own).join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let now = now_epoch();
        let ts = |d: f64| epoch_ts_f64(now + d);
        let ln = |v: Value| format!("{v}\n");
        let call = |at: &str, id: &str, name: &str, input: Value, res: Value| {
            ln(json!({"timestamp": at, "type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
                + &ln(json!({"timestamp": at, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": res}))
        };
        let child_log = subs.join(format!("agent-{aid}.jsonl"));
        let child_meta = subs.join(format!("agent-{aid}.meta.json"));
        let end_ts = ts(-600.0);
        fs::write(&child_log, ln(json!({"timestamp": end_ts, "type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}))).unwrap();
        fs::write(&child_meta, json!({"description": "fault scan", "finished": true}).to_string()).unwrap();
        let touch = |p: &Path, d: f64| fs::File::options().write(true).open(p).unwrap().set_modified(safe_system_time(now + d)).unwrap();
        touch(&child_log, -600.0);
        touch(&child_meta, -600.0);

        let transcript = folder.join(format!("{own}.jsonl"));
        let note = ln(json!({"timestamp": end_ts, "type": "attachment", "attachment": {"type": "queued_command", "commandMode": "task-notification", "prompt":
            format!("<task-notification><task-id>{aid}</task-id><tool-use-id>toolu_h</tool-use-id><status>completed</status><summary>done</summary></task-notification>")}}));
        let base = call(&ts(-900.0), "toolu_h", "Agent", json!({"description": "fault scan"}), json!({"isAsync": true, "status": "async_launched", "agentId": aid})) + &note;
        let send = |d: f64| call(&ts(d), "toolu_sm", "SendMessage", json!({"to": aid, "message": "go on"}), json!({"success": true, "message": "Message queued"}));

        let mut k = knobs();
        k.stop_statuses = vec!["completed".into()];
        let census = std::sync::Arc::new(std::sync::Mutex::new(Census::default()));
        let censuses = Censuses {
            alive: std::sync::Arc::new(move |t, agent| census.lock().unwrap().agent_alive(t, agent, &k)),
            settle: std::sync::Arc::new(|_, _| Some(Vec::new())),
            started: std::sync::Arc::new(move |_| Some(now - 1200.0)),
        };
        let record = json!({"config_home": home.display().to_string(), "session": own});
        let ask = || fleetd_seats::relaunchqueue::live_work(record.as_object().unwrap(), None, &[], Some(&censuses), None, false);

        fs::write(&transcript, format!("{base}{}", send(-60.0))).unwrap();
        assert!(ask().unwrap_err().contains("fault scan"), "message under two minutes holds");

        fs::write(&transcript, format!("{base}{}", send(-300.0))).unwrap();
        assert_eq!(ask(), Ok(()), "untouched helper log past two minutes releases restart");

        fs::OpenOptions::new().append(true).open(&child_log).unwrap()
            .write_all(ln(json!({"timestamp": ts(-295.0), "type": "user", "message": {"role": "user", "content": "go on"}})).as_bytes()).unwrap();
        touch(&child_log, -295.0);
        assert!(ask().unwrap_err().contains("fault scan"), "helper whose own log moved after the message holds");
        let _ = fs::remove_dir_all(&root);
    }

    // danger: stuck: a helper that no longer exists holds its seat's restart to the end of the door's bounds
    /// The read is the one a restart takes: the bound censuses over the transcript.
    #[test]
    fn a_restart_waits_only_for_a_helper_with_no_end_record_and_a_sign_of_life() {
        use fleetd_infra::time::{epoch_ts_f64, now_epoch, safe_system_time};

        let root = temp_dir("dead-helper-restart");
        let (home, own, aid) = (root.join("home"), "62c8595f-2e8c-4b34-9d87-1702fecc5ced", "accc87d928b34c262");
        let folder = home.join("projects/-w-sample");
        let subs = folder.join(own).join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let now = now_epoch();
        let ts = |d: f64| epoch_ts_f64(now + d);
        let ln = |v: Value| format!("{v}\n");
        let call = |at: &str, id: &str, name: &str, input: Value, res: Value| {
            ln(json!({"timestamp": at, "type": "assistant", "message": {"content": [{"type": "tool_use", "id": id, "name": name, "input": input}]}}))
                + &ln(json!({"timestamp": at, "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": id, "content": "ok"}]}, "toolUseResult": res}))
        };
        let notice = |status: &str, summary: &str| ln(json!({"timestamp": ts(-90_000.0), "type": "attachment", "attachment": {"type": "queued_command", "commandMode": "task-notification", "prompt":
            format!("<task-notification><task-id>{aid}</task-id><tool-use-id>toolu_h</tool-use-id><status>{status}</status><summary>{summary}</summary></task-notification>")}}));
        let launch = call(&ts(-100_000.0), "toolu_h", "Agent", json!({"description": "decode lane"}), json!({"isAsync": true, "status": "async_launched", "agentId": aid}));
        let send = |id: &str, ok: bool| call(&ts(-80_000.0), id, "SendMessage", json!({"to": aid, "message": "go on"}), json!({"success": ok}));
        let transcript = folder.join(format!("{own}.jsonl"));
        fs::write(&transcript, format!("{launch}{}{}{}", notice("failed", "failed: API error"), send("toolu_s1", true), send("toolu_s2", false))).unwrap();

        let record = json!({"config_home": home.display().to_string(), "session": own});
        let censuses = background_censuses(&root.join("_global"));
        let ask = || fleetd_seats::relaunchqueue::live_work(record.as_object().unwrap(), None, &[], Some(&censuses), None, false);
        let meta = subs.join(format!("agent-{aid}.meta.json"));
        let log = subs.join(format!("agent-{aid}.jsonl"));
        let touch = |p: &Path, d: f64| fs::File::options().write(true).open(p).unwrap().set_modified(safe_system_time(now + d)).unwrap();
        let mut wrong = Vec::new();
        let mut want = |case: &str, held: bool| {
            let got = ask();
            if got.is_err() != held { wrong.push(format!("{case}: {got:?}")); }
        };

        fs::write(&meta, json!({"description": "decode lane", "finished": true}).to_string()).unwrap();
        want("its meta says finished and it has no transcript", false);

        fs::write(&meta, json!({"description": "decode lane"}).to_string()).unwrap();
        want("just messaged, no transcript yet, no end record", true);
        touch(&meta, -90_000.0);
        want("no end record, no transcript, nothing written for a day", false);

        // A helper that waited on its own work: held while it shows life.
        fs::write(&transcript, format!("{launch}{}", notice("completed", "is waiting on its own background work"))).unwrap();
        fs::write(&log, ln(json!({"timestamp": ts(-30.0), "type": "user", "message": {"role": "user", "content": "go on"}}))).unwrap();
        want("its transcript moved just now", true);
        touch(&log, -90_000.0);
        want("its transcript stood a day with no shell call open", false);
        fs::write(&log, ln(json!({"timestamp": ts(-90_000.0), "type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "b1", "name": "Bash", "input": {"command": "make all"}}]}}))).unwrap();
        touch(&log, -90_000.0);
        want("its transcript stood a day inside a shell call", true);

        // A helper parked on its own background shell has closed tool_use (open is empty) and ended its turn waiting for
        // <task-notification>: it still works until that background shell ends, even past subagent_cap.live_max_age_s.
        let bg_wait = ln(json!({"timestamp": ts(-90_000.0), "type": "assistant", "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "bg1", "name": "Bash", "input": {"command": "long-watch", "run_in_background": true}}]}}))
            + &ln(json!({"timestamp": ts(-90_000.0), "type": "user", "message": {"content": [{"type": "tool_result", "tool_use_id": "bg1", "content": "Command running in background with ID: bshell01."}]}, "toolUseResult": {"backgroundTaskId": "bshell01"}}))
            + &ln(json!({"timestamp": ts(-90_000.0), "type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "waiting for bshell01"}]}}));
        fs::write(&log, &bg_wait).unwrap();
        touch(&log, -90_000.0);
        want("its transcript stood a day parked on its own background shell", true);
        let bg_done = bg_wait
            + &ln(json!({"timestamp": ts(-90_000.0), "type": "user", "message": {"content": "<task-notification><task-id>bshell01</task-id><status>completed</status></task-notification>"}}))
            + &ln(json!({"timestamp": ts(-90_000.0), "type": "assistant", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}));
        fs::write(&log, bg_done).unwrap();
        touch(&log, -90_000.0);
        want("its background shell ended and it finished its turn", false);

        assert!(wrong.is_empty(), "{wrong:#?}");
        let _ = fs::remove_dir_all(&root);
    }

}

#[cfg(test)]
mod hardening_tests {
    use super::*;

    #[test]
    fn census_bounds_extreme_or_invalid_count_budget_without_panicking() {
        let root = std::env::temp_dir().join(format!("fleet-hardening-census-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let payload = json!({"transcript_path": root.join("sess.jsonl")});
        let mut k = Knobs::of(&Settings::empty());
        k.shell_snapshot_s = 60.0;
        let mut c = Census::default();
        for bad in [-1.0, f64::NAN, f64::INFINITY, 1e18, 1e30] {
            k.count_budget_s = bad;
            let _ = c.running(&payload, 1_800_000_000.0, &k);
            let _ = c.live(&payload, None, 1_800_000_000.0, &k);
            let _ = c.shells(&payload, 1_800_000_000.0, &k);
        }
        k.count_budget_s = 1e30;
        assert_eq!(c.running(&payload, 1_800_000_000.0, &k), Ok(BTreeMap::new()));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn cold_notified_recent_child_avoids_reading_full_64mib_parent_window() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("fleet-cold-notified-ab-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-ab");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let parent = root.join("sess-ab.jsonl");
        // Build a 64 MiB parent transcript spanning 2 hours, matching live hub parent transcripts.
        {
            let mut f = std::io::BufWriter::new(fs::File::create(&parent).unwrap());
            let pad = "a".repeat(3900);
            let total_lines = (64 << 20) / 4000;
            for i in 0..total_lines {
                let sec = (i * 7200) / total_lines;
                let h = 10 + sec / 3600;
                let m = (sec % 3600) / 60;
                let s = sec % 60;
                let ts = format!("2026-12-13T{h:02}:{m:02}:{s:02}Z");
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": ts, "pad": pad})).unwrap();
            }
        }
        // Running child whose newest record is 15 seconds before parent EOF.
        let child = subs.join("agent-live1.jsonl");
        let child_row = json!({
            "type": "assistant",
            "timestamp": "2026-12-13T11:59:45Z",
            "message": {"stop_reason": "tool_use", "content": [{"type": "tool_use"}]}
        });
        fs::write(&child, format!("{child_row}\n")).unwrap();

        let mut k = Knobs::of(&Settings::empty());
        k.notify_window_bytes = 64 << 20;
        k.shell_snapshot_s = 60.0;
        let payload = json!({
            "session_id": "sess-ab",
            "transcript_path": parent.to_string_lossy(),
        });
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let mut c = Census::default();

        let rchar_before = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let t0 = Instant::now();
        let rows = c.running(&payload, now, &k).expect("running");
        let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let rchar_delta = fleetd_infra::proc::thread_read_bytes()
            .expect("rchar")
            .saturating_sub(rchar_before);
        eprintln!("AB_LANEEND_COLD_NOTIFIED rchar={rchar_delta} elapsed_ms={elapsed_ms:.2}");
        assert_eq!(rows.get("live1"), Some(&Some(true)), "live child must read running: {rows:?}");
        assert!(
            rchar_delta < 2 << 20,
            "cold notified on recent child must stop after initial chunks, not read full 64 MiB window (read {rchar_delta} bytes)"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn follow_stops_expands_backward_past_attachments_and_keeps_newest_stop() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("fleet-follow-stops-correctness-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-corr");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let parent = root.join("sess-corr.jsonl");
        {
            let mut f = std::io::BufWriter::new(fs::File::create(&parent).unwrap());
            let pad = "p".repeat(3900);
            let total_lines: usize = (4 << 20) / 4000;
            for i in 0..total_lines {
                let sec = (i * 7200) / total_lines;
                let h = 10 + sec / 3600;
                let m = (sec % 3600) / 60;
                let s = sec % 60;
                let ts = format!("2026-12-13T{h:02}:{m:02}:{s:02}Z");
                if i == total_lines / 4 {
                    writeln!(
                        f,
                        "{}",
                        json!({"type": "user", "timestamp": ts, "message": {"content": format!("{NOTE}<task-id>old1</task-id><status>completed</status>")}})
                    )
                    .unwrap();
                    writeln!(
                        f,
                        "{}",
                        json!({"type": "user", "timestamp": ts, "message": {"content": format!("{NOTE}<task-id>dual1</task-id><status>completed</status>")}})
                    )
                    .unwrap();
                } else if i == total_lines.saturating_sub(60) {
                    // Lagging attachment right at the start of the final ~240 KiB chunk must NOT fool floor_ts!
                    writeln!(
                        f,
                        "{}",
                        json!({"type": "attachment", "timestamp": "2026-12-13T09:00:00Z", "pad": pad})
                    )
                    .unwrap();
                } else if i == total_lines.saturating_sub(5) {
                    writeln!(
                        f,
                        "{}",
                        json!({"type": "user", "timestamp": "2026-12-13T11:59:50Z", "message": {"content": format!("{NOTE}<task-id>dual1</task-id><status>completed</status>")}})
                    )
                    .unwrap();
                } else {
                    writeln!(f, "{}", json!({"type": "assistant", "timestamp": ts, "pad": pad})).unwrap();
                }
            }
        }
        let mut k = Knobs::of(&Settings::empty());
        k.notify_window_bytes = 64 << 20;
        k.stop_statuses = vec!["completed".to_owned()];
        let mut c = Census::default();

        // 1. Recent child hits the fast path (stops within first chunk), seeing dual1's newest stop.
        assert!(c.notified(&parent, "dual1", Some("2026-12-13T11:59:00Z"), &k));
        // 2. Older child triggers backward expansion past the lagging attachment and finds its stop!
        assert!(c.notified(&parent, "old1", Some("2026-12-13T10:25:00Z"), &k));
        // 3.
        assert_eq!(c.stop_ts(&parent, "dual1", &k).as_deref(), Some("2026-12-13T11:59:50Z"));
        let _ = fs::remove_dir_all(&root);
    }

    /// A parent bigger than one count's budget converges: each read past the deadline is "budget" and keeps what it read, so
    /// the next goes on. RED ON THE OLD SOURCE: it began at byte 0 each time and a budget it missed once it missed for good.
    #[test]
    fn an_agy_parent_past_the_budget_is_read_to_its_end_over_the_next_reads() {
        let dir = std::env::temp_dir().join(format!("g5-agy-steps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let parent = agy_transcript(&dir.join("brain"), "p");
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        let spawn = |cid: &str| json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": cid}))}).to_string() + "\n";
        let pad = json!({"type": "GENERIC", "content": "x".repeat(1 << 20)}).to_string() + "\n";
        fs::write(&parent, spawn("first") + &pad.repeat(17) + &spawn("last")).unwrap();
        let past = Some(Instant::now());
        for _ in 0..2 {
            assert_eq!(agy_ledger_cached(&parent, past).map(|l| l.ids).map_err(|Unread(how)| how), Err("budget".to_owned()));
        }
        let ids = agy_ledger_cached(&parent, past).map(|l| l.ids).map_err(|Unread(how)| how);
        assert_eq!(ids, Ok(vec!["first".to_owned(), "last".to_owned()]));
        let _ = fs::remove_dir_all(&dir);
    }

    /// P3 `planner-seatlive` A/B benchmark & regression tooth:
    /// 1. `agy_parent_transcript` / `agy_has_child` over a 4 MiB parent transcript + 4 children
    ///    reads the parent once (cold) then O(delta) on growth and ~0 B steady-state across 20 recounts
    ///    instead of re-reading 4 MiB from byte 0 on every `agy_has_child` call.
    /// 2. `Census::agy_count` caches settled `agy_is_running` child tails and `agy_killed` descriptors.
    /// 3. `agy_caches_census()` reports all 3 bounded caches via `fleetd_infra::heap::registered()`.
    #[test]
    fn p3_agy_parent_has_child_and_count_cut_steady_state_rchar_and_track_growth() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("g5-agy-rr-p3-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let brain = dir.join("brain");
        let parent_id = "11111111-1111-4111-8111-111111111111";
        let child_ids = [
            "22222222-2222-4222-8222-222222222221",
            "22222222-2222-4222-8222-222222222222",
            "22222222-2222-4222-8222-222222222223",
            "22222222-2222-4222-8222-222222222224",
        ];
        let parent = agy_transcript(&brain, parent_id);
        fs::create_dir_all(parent.parent().unwrap()).unwrap();
        let pad = "x".repeat(4000);
        {
            let mut f = fs::File::create(&parent).unwrap();
            writeln!(f, "{}", json!({"type": "USER_MESSAGE", "content": "start"})).unwrap();
            for cid in &child_ids {
                writeln!(
                    f,
                    "{}",
                    json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": cid}))})
                )
                .unwrap();
            }
            for _ in 0..1024 {
                writeln!(f, "{}", json!({"type": "PLANNER_RESPONSE", "content": pad})).unwrap();
            }
        }
        // Plant 4 child transcripts (~128 KiB each, 1 running and 3 finished) with `sender=<parent_id>` in line 1
        // and NO `.system_generated/subagents/<cid>.json` descriptors (forcing `agy_has_child` to check spawns!).
        for (idx, cid) in child_ids.iter().enumerate() {
            let child = agy_transcript(&brain, cid);
            fs::create_dir_all(child.parent().unwrap()).unwrap();
            let mut f = fs::File::create(&child).unwrap();
            writeln!(f, "{}", json!({"type": "SYSTEM", "content": format!("[Message] sender={parent_id}")})).unwrap();
            for _ in 0..32 {
                writeln!(f, "{}", json!({"type": "PLANNER_RESPONSE", "content": pad})).unwrap();
            }
            if idx == 0 {
                writeln!(f, "{}", json!({"type": "PLANNER_RESPONSE", "status": "RUNNING", "tool_calls": [{"name": "bash"}]})).unwrap();
            } else {
                writeln!(f, "{}", json!({"type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": []})).unwrap();
            }
        }

        // Wait past the 2.0 s racy-clean window so files are settled.
        std::thread::sleep(std::time::Duration::from_millis(2100));

        let k = Knobs::of(&Settings::empty());
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let mut census = Census::default();
        let child0 = agy_transcript(&brain, child_ids[0]).to_string_lossy().into_owned();
        let parent_s = parent.to_string_lossy().into_owned();

        // Cold pass: resolves parent from child + counts all 4 children.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(agy_parent_transcript(&child0, None).as_deref(), Some(parent_s.as_str()));
        let res0 = census.live(&json!({"transcript_path": child0}), None, now, &k);
        let cold_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert_eq!(res0["live"], 1, "expected 1 live agy child: {res0}");
        assert!(cold_rchar >= 4 << 20, "cold pass should scan the 4 MiB parent once, got {cold_rchar}");

        // Warm steady-state: 20 recounts from child transcript (uncached would read 20 * 4.5 MiB = ~90 MiB!).
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..20 {
            assert_eq!(agy_parent_transcript(&child0, None).as_deref(), Some(parent_s.as_str()));
            let res = census.live(&json!({"transcript_path": child0}), None, now, &k);
            assert_eq!(res["live"], 1);
        }
        let warm_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        eprintln!("P3_BENCH planner_agy: cold_1x={cold_rchar} B, warm_20x={warm_rchar} B (uncached_20x~{} B)", cold_rchar * 20);
        assert!(
            warm_rchar < 64 << 10,
            "20 warm agy recounts must read < 64 KiB total (got {warm_rchar} B vs cold 1x {cold_rchar} B)"
        );

        // Control: appending a 5th running child to the 4 MiB parent reads ONLY O(delta), not 4 MiB again!
        let child5_id = "22222222-2222-4222-8222-222222222225";
        let child5 = agy_transcript(&brain, child5_id);
        fs::create_dir_all(child5.parent().unwrap()).unwrap();
        fs::write(
            &child5,
            format!(
                "{}\n{}\n",
                json!({"type": "SYSTEM", "content": format!("[Message] sender={parent_id}")}),
                json!({"type": "PLANNER_RESPONSE", "status": "RUNNING", "tool_calls": [{"name": "bash"}]})
            ),
        )
        .unwrap();
        let mut pf = fs::OpenOptions::new().append(true).open(&parent).unwrap();
        writeln!(
            pf,
            "{}",
            json!({"type": "GENERIC", "content": format!("Created the following subagent: {}", json!({"conversationId": child5_id}))})
        )
        .unwrap();
        drop(pf);

        let r2 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(
            agy_parent_transcript(&child5.to_string_lossy(), None).as_deref(),
            Some(parent_s.as_str())
        );
        let res2 = census.live(&json!({"transcript_path": child0}), None, now, &k);
        let growth_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r2);
        assert_eq!(res2["live"], 2, "newly spawned child5 must be counted: {res2}");
        assert!(
            growth_rchar < 256 << 10,
            "growth recount must read only O(delta) (< 256 KiB), got {growth_rchar} B"
        );

        // Verify heap_census registration with finite bounds.
        let reg = fleetd_infra::heap::registered();
        for owner in ["planner.census.agy_spawns", "planner.census.agy_head_senders", "planner.census.agy_msg_senders"] {
            let r = reg.iter().find(|r| r.owner == owner).unwrap_or_else(|| panic!("missing {owner} in heap::registered"));
            assert_eq!(r.bound, Some(AGY_CACHE_CAP));
        }

        let _ = fs::remove_dir_all(&dir);
    }

    /// The hooks ask this of every agy call: a helper names its parent, a conversation agy opened in a pane names none, and
    /// where neither record is there the question stays open. A helper resumed in a pane is a main conversation.
    #[test]
    fn a_helper_conversation_names_its_parent_until_a_pane_opens_it() {
        let dir = std::env::temp_dir().join(format!("g5-caller-parent-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let (main, helper) = ("11111111-1111-4111-8111-111111111111", "22222222-2222-4222-8222-222222222222");
        let home = |own: &str| dir.join("brain").join(own).join(".system_generated");
        for (own, sender) in [(main, helper), (helper, main)] {
            fs::create_dir_all(home(own).join("messages")).unwrap();
            fs::create_dir_all(home(own).join("logs")).unwrap();
            fs::write(home(own).join("messages/m.json"), json!({"sender": sender}).to_string()).unwrap();
            fs::write(home(own).join("logs/transcript.jsonl"), "{}\n").unwrap();
        }
        let envelope = format!("Created At: x\nCreated the following subagent:\n{}", json!({"conversationId": helper}));
        // A command's output and a file view quote the envelope; neither spawned anything.
        let quoted = format!("Created At: x\nCommand exited with code 0.\n{envelope}");
        let said = format!("{}\n{}\n", json!({"type": "GENERIC", "content": quoted}), json!({"type": "VIEW_FILE", "content": envelope}));
        fs::write(home(main).join("logs/transcript.jsonl"), &said).unwrap();
        let ask = |own: &str| caller_parent(&json!({"transcript_path": home(own).join(format!("logs/{own}.jsonl"))}));
        assert!(ask(helper)["unread"].is_string(), "a quoted envelope is no spawn: {}", ask(helper));
        fs::write(home(main).join("logs/transcript.jsonl"), format!("{said}{}\n", json!({"type": "GENERIC", "content": envelope}))).unwrap();
        assert_eq!(ask(helper), json!({"parent": main}));
        let open = |own: &str| {
            fs::create_dir_all(dir.join("presence")).unwrap();
            fs::write(dir.join("presence").join(format!("{own}.lock")), "").unwrap();
        };
        assert!(ask(main)["unread"].is_string(), "no lock and no parent proves nothing");
        open(main);
        assert_eq!(ask(main), json!({"parent": null}));
        assert_eq!(ask(helper), json!({"parent": main}));
        open(helper);
        assert_eq!(ask(helper), json!({"parent": null}), "a helper resumed in a pane is a main conversation");
        assert!(caller_parent(&json!({"transcript_path": "/home/u/.claude/projects/p/s.jsonl"}))["unread"].is_string());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn g2_claude_tail_caches_at_rest_and_slides_on_append() {
        use std::io::Write as _;
        let dir = std::env::temp_dir().join(format!("g5-g2-planner-tail-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent-c1.jsonl");
        let pad = "a".repeat(250);
        {
            let mut f = fs::File::create(&path).unwrap();
            for i in 0..1000 {
                writeln!(
                    f,
                    "{}",
                    json!({"type": "assistant", "timestamp": "2026-12-14T00:00:00Z", "seq": i, "pad": pad})
                )
                .unwrap();
            }
        }
        let window = 65_536u64;
        let cold = tail(&path, window).expect("cold tail");
        assert!(cold.iter().any(|l| l.contains("\"seq\":999")));

        // At rest: 5 repeat tail() calls must read 0 bytes.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for _ in 0..5 {
            let hit = tail(&path, window).expect("warm tail");
            assert_eq!(hit, cold);
        }
        let rest_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(rest_rchar < 1024, "at-rest planner tail() must read 0 file bytes, got {rest_rchar}");

        // Append 5 small lines (~120 B each): must read only O(delta + proof), not 5 * 64 KiB = 320 KiB.
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for i in 1000..1005 {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            writeln!(
                f,
                "{}",
                json!({"type": "assistant", "timestamp": "2026-12-14T00:01:00Z", "seq": i, "msg": "step"})
            )
            .unwrap();
            drop(f);
            let got = tail(&path, window).expect("append tail");
            assert!(
                got.iter().any(|l| l.contains(&format!("\"seq\":{i}"))),
                "appended line seq={i} must appear in tail"
            );
        }
        let append_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(
            append_rchar < 16 << 10,
            "5 small appends on 64 KiB planner tail must read < 16 KiB (not 320 KiB), got {append_rchar}"
        );

        // Rotate/replace inode: must reset and read fresh content.
        let tmp = dir.join("agent-c1.tmp");
        fs::write(&tmp, "{\"type\":\"assistant\",\"seq\":9999}\n").unwrap();
        fs::rename(&tmp, &path).unwrap();
        let rotated = tail(&path, window).expect("rotated tail");
        assert!(rotated.iter().any(|l| l.contains("\"seq\":9999")));
        assert!(!rotated.iter().any(|l| l.contains("\"seq\":1004")));

        // Symlink must be refused.
        let link = dir.join("agent-link.jsonl");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(tail(&link, window).is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn proc_readers_refuse_symlinks_and_read_regular_files() {
        let dir = std::env::temp_dir().join(format!(
            "census-proc-failopen-{}-{}",
            std::process::id(),
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap_or([0x3c; 8]))
        ));
        let proc = dir.join("proc");
        fs::create_dir_all(&proc).unwrap();

        let outside_stat = dir.join("outside-stat");
        fs::write(
            &outside_stat,
            "100 (bash) S 42 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 500 0 0\n",
        )
        .unwrap();
        fs::create_dir_all(proc.join("100")).unwrap();
        std::os::unix::fs::symlink(&outside_stat, proc.join("100/stat")).unwrap();
        assert!(
            stat_field(&proc, 100, 1).is_none(),
            "stat_field must refuse a symlinked /proc/<pid>/stat"
        );

        let outside_btime = dir.join("outside-btime");
        fs::write(&outside_btime, "btime 1700000000\n").unwrap();
        std::os::unix::fs::symlink(&outside_btime, proc.join("stat")).unwrap();
        let out_file = dir.join("sess1/tasks/sh1.output");
        fs::create_dir_all(out_file.parent().unwrap()).unwrap();
        fs::write(&out_file, b"").unwrap();
        fs::create_dir_all(proc.join("200/fd")).unwrap();
        fs::write(
            proc.join("200/stat"),
            "200 (python3) S 1 1 1 0 -1 0 0 0 0 0 0 0 0 0 20 0 1 0 500 0 0\n",
        )
        .unwrap();
        fs::write(proc.join("200/cmdline"), b"python3\0script.py\0").unwrap();
        std::os::unix::fs::symlink(&out_file, proc.join("200/fd/1")).unwrap();
        let snap_link = held_shell_snapshot(&proc, &mut HashMap::new()).unwrap();
        assert!(
            snap_link["sess1"]["sh1"].started.is_none(),
            "held_shell_snapshot must refuse a symlinked /proc/stat"
        );
        // Control: regular /proc/stat supplies boot time.
        fs::remove_file(proc.join("stat")).unwrap();
        fs::write(proc.join("stat"), "btime 1700000000\n").unwrap();
        let snap_reg = held_shell_snapshot(&proc, &mut HashMap::new()).unwrap();
        assert!(
            snap_reg["sess1"]["sh1"].started.is_some(),
            "regular /proc/stat must supply shell start time"
        );

        let outside_cmdline = dir.join("outside-cmdline");
        fs::write(&outside_cmdline, b"sleep\x0060\0").unwrap();
        fs::create_dir_all(proc.join("300")).unwrap();
        std::os::unix::fs::symlink(&outside_cmdline, proc.join("300/cmdline")).unwrap();
        assert!(
            cmdline(&proc, 300).is_none(),
            "cmdline must refuse a symlinked /proc/<pid>/cmdline"
        );
        // Control: regular cmdline is bounded to 8192 bytes.
        fs::create_dir_all(proc.join("301")).unwrap();
        fs::write(proc.join("301/cmdline"), vec![b'a'; 9000]).unwrap();
        assert_eq!(cmdline(&proc, 301).unwrap().len(), 8192);

        let outside_children = dir.join("outside-children");
        fs::write(&outside_children, "401\n").unwrap();
        fs::create_dir_all(proc.join("400/task/400")).unwrap();
        fs::write(
            proc.join("400/cmdline"),
            b"bash\0/tmp/shell-snapshots/snapshot-bash-1.sh\0",
        )
        .unwrap();
        std::os::unix::fs::symlink(&outside_children, proc.join("400/task/400/children")).unwrap();
        fs::create_dir_all(proc.join("401")).unwrap();
        fs::write(proc.join("401/cmdline"), b"sleep\x0060\0").unwrap();
        assert!(
            Pass::new(&proc, &mut HashMap::new()).idle(400).is_none(),
            "a holders pass must refuse a symlinked /proc/<pid>/task/<pid>/children"
        );
        // Control: regular children file detects idle wrapper.
        fs::remove_file(proc.join("400/task/400/children")).unwrap();
        fs::write(proc.join("400/task/400/children"), "401\n").unwrap();
        assert_eq!(Pass::new(&proc, &mut HashMap::new()).idle(400), Some(true));

        // Control: real /proc/self/auxv still resolves clock ticks.
        assert!(
            clock_ticks().is_some_and(|hz| hz > 0.0),
            "clock_ticks must read /proc/self/auxv via read_regular"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn shell_owners_and_holders_avoid_full_transcript_and_parent_reads() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("fleet-shell-read-cure-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sess = dir.join("sess-cure");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = "p".repeat(3800);

        // Anchor timestamps near current wall clock so file mtimes (>= started - OWNER_SLACK_S) are realistic.
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let fmt_ts = |ep: f64| fleetd_infra::time::epoch_ts(ep as i64);

        // 1. A 4 MiB finished subagent transcript spanning [now - 10800s .. now - 60s] with an early shell start
        //    `b_early` at `now - 10500s` (near byte 0) and a recent finish line at EOF.
        let big_fin = subs.join("agent-bigfin.jsonl");
        {
            let mut f = fs::File::create(&big_fin).unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 10800.0),
                    "message": {"content": "boot"}
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 10500.0),
                    "toolUseResult": {"backgroundTaskId": "b_early"},
                    "message": {"content": [{"type": "tool_result"}]}
                })
            )
            .unwrap();
            let total_lines = 1150usize;
            for i in 0..total_lines {
                let ts = fmt_ts(now - 10400.0 + (i as f64 / total_lines as f64) * 10300.0);
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": ts, "pad": pad})).unwrap();
            }
            writeln!(
                f,
                "{}",
                json!({
                    "type": "assistant",
                    "timestamp": fmt_ts(now - 60.0),
                    "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}
                })
            )
            .unwrap();
        }
        assert!(fs::metadata(&big_fin).unwrap().len() >= 4 << 20);

        // Cold search for a recent shell (`now - 120s`, not in `big_fin`) must stop after tail chunks (< 1.5 MiB),
        // NOT scan the full 4+ MiB file from byte 0.
        let mut k = Knobs::of(&Settings::empty());
        k.shell_search_max = 16;
        let mut census = Census::default();
        let live_recent = BTreeMap::from([(
            "b_recent".to_owned(),
            Shell { pids: vec![11], started: Some(now - 120.0), ..Shell::default() },
        )]);
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (owners, unproven) = census
            .shell_owners(&sess, &live_recent, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("recent shell unread: {w}"));
        let read_recent = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(unproven.is_empty(), "recent shell must settle cleanly: {unproven:?}");
        assert_eq!(owners["b_recent"], Some(PathBuf::new()));
        assert!(
            read_recent < 1_500_000,
            "recent shell on 4+ MiB transcript must stop via backward timestamp cutoff (< 1.5 MiB), read {read_recent} B"
        );

        // Control: asking for `b_early` (`started = now - 10500s`) expands backward from `ix.floor` and finds it!
        let live_early = BTreeMap::from([(
            "b_early".to_owned(),
            Shell { pids: vec![12], started: Some(now - 10500.0), ..Shell::default() },
        )]);
        let (owners_early, unproven_early) = census
            .shell_owners(&sess, &live_early, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("early shell unread: {w}"));
        assert!(unproven_early.is_empty());
        assert_eq!(
            owners_early["b_early"],
            Some(big_fin.clone()),
            "older shell near byte 0 must still be found via backward expansion"
        );

        // 2. Birth-time filter: a 4 MiB finished transcript born at `now - 60s` MUST NOT be scanned for an old shell
        //    started at `now - 7200s` (2 hours earlier), while a transcript with NO head timestamps fails open.
        let born_later = subs.join("agent-bornlater.jsonl");
        {
            let mut f = fs::File::create(&born_later).unwrap();
            for _ in 0..1050 {
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": fmt_ts(now - 60.0), "pad": pad})).unwrap();
            }
        }
        let no_ts = subs.join("agent-nots.jsonl");
        fs::write(
            &no_ts,
            format!(
                "{}\n",
                json!({"type": "user", "toolUseResult": {"backgroundTaskId": "b_old_nots"}, "message": {"content": [{"type": "tool_result"}]}})
            ),
        )
        .unwrap();

        let mut census_bt = Census::default();
        // Remove big_fin so this sub-check isolates born_later + no_ts.
        fs::remove_file(&big_fin).unwrap();
        let live_old_miss = BTreeMap::from([(
            "b_old_miss".to_owned(),
            Shell { pids: vec![13], started: Some(now - 7200.0), ..Shell::default() },
        )]);
        let r1 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let (owners_bt, unproven_bt) = census_bt
            .shell_owners(&sess, &live_old_miss, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("birth-time miss unread: {w}"));
        let read_bt = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r1);
        assert!(unproven_bt.is_empty());
        assert_eq!(owners_bt["b_old_miss"], Some(PathBuf::new()));
        assert!(
            read_bt < 256 << 10,
            "4+ MiB transcript born 2h after shell started must be skipped via head timestamp (< 256 KiB), read {read_bt} B"
        );

        // Fail-open control: transcript without head timestamps still finds `b_old_nots`.
        let live_old_nots = BTreeMap::from([(
            "b_old_nots".to_owned(),
            Shell { pids: vec![14], started: Some(now - 7200.0), ..Shell::default() },
        )]);
        let (owners_nots, unproven_nots) = census_bt
            .shell_owners(&sess, &live_old_nots, now, None, &k)
            .unwrap_or_else(|Unread(w)| panic!("no-ts unread: {w}"));
        assert!(unproven_nots.is_empty());
        assert_eq!(owners_nots["b_old_nots"], Some(no_ts.clone()));

        // 3. `holders()` skips running subagents AND skips reading `parent.jsonl` on young shells (< YOUNG_S),
        //    and seamlessly attributes the shell if that running subagent later finishes while the shell stays live!
        fs::remove_file(&born_later).unwrap();
        fs::remove_file(&no_ts).unwrap();
        let parent = with_ext(&sess, "jsonl");
        {
            let mut f = fs::File::create(&parent).unwrap();
            for _ in 0..1050 {
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": fmt_ts(now - 30.0), "pad": pad})).unwrap();
            }
        }
        let running_sub = subs.join("agent-running.jsonl");
        {
            let mut f = fs::File::create(&running_sub).unwrap();
            for _ in 0..1050 {
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": fmt_ts(now - 100.0), "pad": pad})).unwrap();
            }
            writeln!(
                f,
                "{}",
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 10.0),
                    "toolUseResult": {"backgroundTaskId": "b_young_run"},
                    "message": {"content": [{"type": "tool_result"}]}
                })
            )
            .unwrap();
            writeln!(
                f,
                "{}",
                json!({
                    "type": "assistant",
                    "timestamp": fmt_ts(now - 5.0),
                    "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}
                })
            )
            .unwrap();
        }
        let mut census_h = Census {
            procs: Some((
                Instant::now(),
                Arc::new(BTreeMap::from([(
                    "sess-cure".to_owned(),
                    BTreeMap::from([(
                        "b_young_run".to_owned(),
                        Shell { pids: vec![15], started: Some(now - 10.0), ..Shell::default() },
                    )]),
                )])),
            )),
            ..Census::default()
        };
        let running_set = BTreeSet::from([running_sub.clone()]);
        let mut why = Map::new();
        let r2 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let held_while_running = census_h
            .holders(&sess, now, &running_set, None, &k, &mut why)
            .unwrap_or_else(|Unread(w)| panic!("holders while running unread: {w}"))
            .unwrap();
        let read_holders = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r2);
        assert!(why.is_empty(), "holders while running must not fail: {why:?}");
        assert!(held_while_running.is_empty(), "running agent's own shell is not counted as a finished holder");
        assert!(
            read_holders < 256 << 10,
            "holders() must skip running 4+ MiB subagent and 4+ MiB parent on young shell (< 256 KiB), read {read_holders} B"
        );

        // Transition: now `running_sub` finishes (harness writes `.meta.json` `finished: true`, `running_set` becomes
        // empty) while `b_young_run` stays live! Because `owners` was NOT poisoned as parent-owned while `running_sub`
        // was skipped, `holders()` must now discover `running_sub` as the finished owner (and read < 1.5 MiB via
        // backward chunking!).
        fs::write(subs.join("agent-running.meta.json"), r#"{"finished": true}"#).unwrap();
        let r3 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        let held_after_finish = census_h
            .holders(&sess, now, &BTreeSet::new(), None, &k, &mut why)
            .unwrap_or_else(|Unread(w)| panic!("holders after finish unread: {w}"))
            .unwrap();
        let read_after = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r3);
        assert!(why.is_empty(), "holders after finish must not fail: {why:?}");
        assert_eq!(
            held_after_finish.get(&running_sub),
            Some(&vec!["b_young_run".to_owned()]),
            "once the running subagent finishes, its live shell must be attributed to it"
        );
        assert!(
            read_after < 1_500_000,
            "post-finish attribution of young shell must use backward tail scan (< 1.5 MiB), read {read_after} B"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_packed_transcript_and_subagent_are_read_by_census() {
        use fleetd_infra::transcript::stored_frame;

        let dir = std::env::temp_dir().join(format!("g5-census-packed-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let proj = dir.join("projects/-w");
        let sess = proj.join("sess-1");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();

        let parent_packed = proj.join("sess-1.jsonl.zst");
        let parent_plain = format!("{}\n", json!({
            "type": "user",
            "timestamp": "2026-12-20T10:00:10Z",
            "message": {"role": "user", "content": "<task-notification><task-id>a1</task-id><status>completed</status></task-notification>"}
        }));
        fs::write(&parent_packed, stored_frame(parent_plain.as_bytes())).unwrap();

        let sub_packed = subs.join("agent-a1.jsonl.zst");
        let sub_plain = format!("{}\n", json!({
            "type": "assistant",
            "timestamp": "2026-12-20T10:00:05Z",
            "message": {
                "role": "assistant",
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 100, "cache_read_input_tokens": 200, "cache_creation_input_tokens": 50, "output_tokens": 25},
                "content": [{"type": "text", "text": "done"}]
            }
        }));
        fs::write(&sub_packed, stored_frame(sub_plain.as_bytes())).unwrap();
        fs::write(subs.join("agent-a1.meta.json"), r#"{"finished": true}"#).unwrap();

        let payload = json!({
            "transcript_path": parent_packed.to_string_lossy(),
            "tool_input": {"to": "a1"}
        });
        assert_eq!(session_dir(&payload), Some(sess.clone()), "session_dir must strip .jsonl.zst");
        assert!(finished_record(&sub_packed, None), "finished_record must map .jsonl.zst to .meta.json");

        let k = Knobs::of(&Settings::empty());
        assert_eq!(Census::held_tokens(&payload, &k), Some(375), "held_tokens must read packed subagent");

        let found = every_transcript(&sess).unwrap();
        assert_eq!(found.len(), 1, "every_transcript must find packed subagent: {found:?}");
        assert_eq!(found[0].0, sub_packed);

        let mut census = Census::default();
        assert_eq!(census.agent_alive(&parent_packed, Some("a1"), &k), Some(false), "packed finished subagent is not running");

        // Corrupt packed subagent must return None (UNKNOWN), never false. The harness's finish
        // flag goes away first: is_running asks finished_record before it reads the tail (the
        // order that made a cold census cheap), so with `finished: true` still in
        // agent-a1.meta.json a broken file correctly answers "not running" and this half would
        // prove nothing about a broken file alone.
        fs::remove_file(subs.join("agent-a1.meta.json")).unwrap();
        fs::write(&sub_packed, b"corrupt-zst").unwrap();
        assert_eq!(Census::held_tokens(&payload, &k), None);
        assert_eq!(census.agent_alive(&parent_packed, Some("a1"), &k), None);
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: finished subagent transcripts must not stay pinned in the 16 MiB raw
    /// PLANNER_TAIL_CACHE (evicting active subagents across 300+ finished children) nor force
    /// fresh Census callers to re-read multi-MiB dead tails.
    #[test]
    fn settled_subagents_do_not_pin_raw_tails_or_thrash_across_fresh_censuses() {
        let dir = std::env::temp_dir().join(format!(
            "census-settled-tail-evict-{}-{}",
            std::process::id(),
            fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<8>().unwrap_or([0x64; 8]))
        ));
        let sess = dir.join("sess-settled");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let parent = dir.join("sess-settled.jsonl");
        fs::write(&parent, "{}\n").unwrap();

        let pad = "p".repeat(4000);
        let mut finished_blob = String::with_capacity(70_000);
        for i in 0..16 {
            finished_blob.push_str(
                &json!({"type": "assistant", "timestamp": "2026-12-24T10:00:00Z", "seq": i, "pad": pad}).to_string(),
            );
            finished_blob.push('\n');
        }
        finished_blob.push_str(
            &json!({"type": "assistant", "timestamp": "2026-12-24T10:01:00Z", "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}}).to_string(),
        );
        finished_blob.push('\n');

        let mut finished_paths = Vec::new();
        for i in 0..40usize {
            let p = subs.join(format!("agent-fin-{i:02}.jsonl"));
            fs::write(&p, &finished_blob).unwrap();
            finished_paths.push(p);
        }
        let running_path = subs.join("agent-live-00.jsonl");
        let mut live_blob = finished_blob.clone();
        live_blob.push_str(
            &json!({"type": "assistant", "timestamp": "2026-12-24T10:02:00Z", "message": {"content": [{"type": "tool_use", "id": "tu-1", "name": "Bash", "input": {"command": "echo working"}}]}}).to_string(),
        );
        live_blob.push('\n');
        fs::write(&running_path, &live_blob).unwrap();

        let _clk = fleetd_infra::time::advance_test_clock(std::time::Duration::from_secs(3));
        let k = Knobs::of(&Settings::empty());

        let mut c1 = Census::default();
        for (i, p) in finished_paths.iter().enumerate() {
            let res = c1.is_running(&sess, &format!("fin-{i:02}"), p, None, &k);
            assert_eq!(res.map(|r| r.0), Some(false), "finished subagent {i} must read not running");
        }
        let live_res = c1.is_running(&sess, "live-00", &running_path, None, &k);
        assert_eq!(live_res.map(|r| r.0), Some(true), "live subagent must read running");

        let pinned_finished = {
            let guard = planner_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
            finished_paths.iter().filter(|p| guard.entries.iter().any(|(k, _)| k == *p)).count()
        };
        let live_pinned = {
            let guard = planner_tail_cache().lock().unwrap_or_else(|e| e.into_inner());
            guard.entries.iter().any(|(k, _)| k == &running_path)
        };

        // Fresh Census caller scanning the same 40 finished subagents must hit compact settled cache with ~0 bytes read.
        let mut c2 = Census::default();
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        for (i, p) in finished_paths.iter().enumerate() {
            let res = c2.is_running(&sess, &format!("fin-{i:02}"), p, None, &k);
            assert_eq!(res.map(|r| r.0), Some(false));
        }
        let fresh_rchar = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        eprintln!(
            "[METRIC planner_settled_40] pinned_finished={pinned_finished} live_pinned={live_pinned} fresh_rchar={fresh_rchar}"
        );
        assert_eq!(
            pinned_finished, 0,
            "finished subagents must be evicted from 16 MiB raw PLANNER_TAIL_CACHE, still pinned {pinned_finished}"
        );
        assert!(live_pinned, "running subagent must stay warm in PLANNER_TAIL_CACHE");
        assert!(
            fresh_rchar < 64 << 10,
            "fresh Census over 40 settled finished subagents must read < 64 KiB (not 2.6 MiB), read {fresh_rchar} B"
        );

        // Appending a new tool_use to a previously finished subagent must invalidate the settled walk cache.
        fs::write(&finished_paths[0], &live_blob).unwrap();
        let resumed = c2.is_running(&sess, "fin-00", &finished_paths[0], None, &k);
        assert_eq!(resumed.map(|r| r.0), Some(true), "resumed subagent must invalidate settled walk cache");

        // The hourly list reads long-ended helpers through the restart door's rows: more of them than one seat's folders
        // held before (4096) are each read once, never their meta again on the next pass.
        let many = dir.join("sess-many");
        fs::create_dir_all(many.join("subagents")).unwrap();
        for i in 0..4200usize {
            fs::write(many.join(format!("subagents/agent-old{i}.jsonl")), "{}\n").unwrap();
            fs::write(many.join(format!("subagents/agent-old{i}.meta.json")), r#"{"finished": true}"#).unwrap();
        }
        let mut c3 = Census::default();
        let patient = Knobs { count_budget_s: 600.0, ..k.clone() };
        let later = fleetd_infra::time::now_epoch() + 100_000.0;
        assert_eq!(c3.helper_door_rows(&many, later, &patient).map(|r| r.len()), Ok(4200));
        assert_eq!(c3.settled.len(), 4200, "every ended helper is remembered, none read again while unchanged");
        // The hourly list's budget stands only while it counts: the spawn door keeps its own.
        let budget = || Knobs::of(&Settings::empty()).count_budget_s;
        assert_eq!((with_count_budget(10.0, budget), budget()), (10.0, 0.7));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn asked_in_parses_duration_units_and_skips_short_starts_before_real_waits() {
        assert_eq!(spelled_s("0s (it"), 0.0);
        assert_eq!(spelled_s("30s (it"), 30.0);
        assert_eq!(spelled_s("120s (it"), 120.0);
        assert_eq!(spelled_s("1m 20s (it"), 80.0);
        assert_eq!(spelled_s("1h 4m 26s, (it"), 3866.0);
        assert_eq!(spelled_s("500ms (it"), 0.0);
        assert_eq!(spelled_s("-5s (it"), 0.0);
        assert_eq!(spelled_s("infs (it"), 0.0);

        let names = BTreeMap::from([("u2".to_owned(), "Poll".to_owned())]);
        let scripts = BTreeMap::from([
            ("7406".to_owned(), "ssh node-a".to_owned()),
            ("7407".to_owned(), "rm -rf $D".to_owned()),
        ]);
        let make = |body: &str| json!({
            "type": "user",
            "timestamp": "2026-12-25T04:54:24.045Z",
            "message": {"content": [{"type": "tool_result", "tool_use_id": "u2",
                "content": format!("<event nonce=\"n\" kind=\"repl-status\">{body}</event>")}]}
        });
        // Single 0s start hint is rejected at min_stood_s = 30.
        let zero = make("#7406 running for 4m 30s, and its Bash call hasn&#39;t started after 0s (it may be waiting for the user to answer a permission prompt). Poll again.");
        assert!(asked_in(&zero, &names, &scripts, 30.0).is_none());
        // Missing "started after " is rejected even when min_stood_s = 0.
        let no_after = make("#7406 running (it may be waiting for the user to answer a permission prompt).");
        assert!(asked_in(&no_after, &names, &scripts, 0.0).is_none());
        // Multi-eval event: a 0s hint followed by a 2m 5s wait skips the 0s hint and returns the real wait.
        let both = make("#7406 running for 4m 30s, and its Bash call hasn&#39;t started after 0s (it may be waiting for the user to answer a permission prompt); #7407 running for 3m, and its Bash call hasn&#39;t started after 2m 5s (it may be waiting for the user to answer a permission prompt).");
        let got = asked_in(&both, &names, &scripts, 30.0).expect("must match second eval past threshold");
        assert_eq!((got.eval.as_str(), got.cmd.as_str(), got.stood), ("7407", "rm -rf $D", 125.0));
    }

    #[test]
    fn asked_told_is_silent_only_while_a_command_the_census_holds_still_runs() {
        let live = BTreeMap::from([("bg1".to_owned(), Shell::default())]);
        assert!(!asked_told(&["bg1".to_owned(), "bg2".to_owned()], &live));
        // A background start whose end was never told (TaskStop, restart, a dead shell) reads dead: not held, so told.
        assert!(asked_told(&["dead".to_owned()], &live));
        // No background command at all: told.
        assert!(asked_told(&[], &live));
    }

    /// danger: stuck: agy_is_running reads full 64 KiB tail_bytes upfront on every cold AGY child transcript instead of probing 4 KiB -> 16 KiB -> tail_bytes
    #[test]
    fn agy_is_running_probes_progressively_before_full_tail_bytes() {
        let dir = std::env::temp_dir().join(format!("census-agy-prog-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let done_path = dir.join("done.jsonl");
        let live_path_a = dir.join("live-a.jsonl");
        let live_path_b = dir.join("live-b.jsonl");
        let wide_path = dir.join("wide.jsonl");
        let pad = "p".repeat(1000);
        let mut prefix = String::with_capacity(140_000);
        for i in 0..130usize {
            prefix.push_str(&json!({"type": "TOOL", "i": i, "pad": pad}).to_string());
            prefix.push('\n');
        }
        let done_line = json!({"type": "PLANNER_RESPONSE", "status": "DONE", "tool_calls": []}).to_string();
        let live_line = json!({"type": "PLANNER_RESPONSE", "status": "RUNNING", "tool_calls": ["x"]}).to_string();
        let wide_line = json!({"type": "PLANNER_RESPONSE", "status": "RUNNING", "tool_calls": ["x"], "blob": "w".repeat(9_000)}).to_string();
        fs::write(&done_path, format!("{prefix}{done_line}\n")).unwrap();
        fs::write(&live_path_a, format!("{prefix}{live_line}\n")).unwrap();
        fs::write(&live_path_b, format!("{prefix}{live_line}\n")).unwrap();
        fs::write(&wide_path, format!("{prefix}{wide_line}\n")).unwrap();

        let k = Knobs::of(&Settings::empty());
        let mark = fleetd_infra::proc::thread_read_mark();
        let live_a = agy_is_running(&live_path_a, &k, None).map_err(|Unread(s)| s).unwrap();
        let live_b = agy_is_running(&live_path_b, &k, None).map_err(|Unread(s)| s).unwrap();
        let delta = fleetd_infra::proc::thread_read_delta(mark).expect("thread_read_delta");
        let wide_v = agy_is_running(&wide_path, &k, None).map_err(|Unread(s)| s).unwrap();
        let done_v = agy_is_running(&done_path, &k, None).map_err(|Unread(s)| s).unwrap();
        let _ = fs::remove_dir_all(&dir);

        assert_eq!(live_a, (true, false));
        assert_eq!(live_b, (true, false));
        assert_eq!(wide_v, (true, false));
        assert_eq!(done_v, (false, false));
        assert!(
            delta < 24 * 1024,
            "cold agy_is_running over two 130 KiB transcripts must probe progressively (< 24 KiB), read {delta} B"
        );
    }

    /// danger: stuck: `helper_door_rows` called uncached `finished_record` on every silent finished subagent on
    /// every warm call, re-reading 1,000+ `.meta.json` files per seat tick instead of consulting `self.settled`.
    #[test]
    fn helper_door_rows_skips_rereading_settled_finished_metas_on_warm_calls() {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("census-door-settled-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sess = dir.join("sess-door");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let pad = "m".repeat(4096);
        let meta_body = json!({"finished": true, "description": pad}).to_string();
        for i in 0..200usize {
            let id = format!("f{i:03}");
            fs::write(subs.join(format!("agent-{id}.jsonl")), b"{\"type\":\"assistant\"}\n").unwrap();
            fs::write(subs.join(format!("agent-{id}.meta.json")), &meta_body).unwrap();
        }
        let mut k = Knobs::of(&Settings::empty());
        k.live_max_age_s = 10.0;
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64() + 3600.0;
        let mut census = Census {
            procs: Some((Instant::now(), Arc::default())),
            ..Census::default()
        };
        let cold = census.helper_door_rows(&sess, now, &k).unwrap();
        assert_eq!(cold.len(), 200);
        assert!(cold.iter().all(|(_, _, v)| *v == HelperVerdict::Ended));

        let mark = fleetd_infra::proc::thread_read_mark();
        let warm = census.helper_door_rows(&sess, now, &k).unwrap();
        let warm_read = fleetd_infra::proc::thread_read_delta(mark).expect("thread_read_delta");
        assert_eq!(warm.len(), 200);
        assert!(warm.iter().all(|(_, _, v)| *v == HelperVerdict::Ended));
        assert!(
            warm_read < 32 * 1024,
            "warm helper_door_rows must reuse settled verdicts without re-reading 200 meta.json files (< 32 KiB), read {warm_read} B"
        );

        // Appending a new running line (and clearing finished meta, as a resumed helper does past META_SLACK_S)
        // invalidates the settled stamp immediately.
        let resumed = subs.join("agent-f000.jsonl");
        fs::write(subs.join("agent-f000.meta.json"), json!({"description": "resumed"}).to_string()).unwrap();
        fs::write(
            &resumed,
            format!(
                "{}\n",
                json!({"type": "user", "message": {"content": "resumed"}})
            ),
        )
        .unwrap();
        let now_live = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let after = census.helper_door_rows(&sess, now_live, &k).unwrap();
        assert!(
            after.iter().any(|(id, _, v)| id == "f000" && matches!(v, HelperVerdict::Runs(Runs::Working))),
            "modified transcript must invalidate settled cache and report Working"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// danger: stuck: `holders()` skipped running subagents even when `self.tails` already held their live shell
    /// and never cached aged parent-owned shells while any running subagent was skipped, re-scanning finished
    /// transcripts on every tick until blowing `subagent_cap.count_budget_s`.
    #[test]
    fn holders_resolves_running_tail_shells_and_caches_aged_parent_shells() {
        use std::io::Write;
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("census-holders-run-{}-{nanos}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let sess = dir.join("sess-hr");
        let subs = sess.join("subagents");
        fs::create_dir_all(&subs).unwrap();
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let fmt_ts = |ep: f64| fleetd_infra::time::epoch_ts(ep as i64);
        let pad = "q".repeat(3600);
        for i in 0..20usize {
            let p = subs.join(format!("agent-fin{i:02}.jsonl"));
            let mut f = fs::File::create(&p).unwrap();
            for j in 0..60usize {
                writeln!(f, "{}", json!({"type": "assistant", "timestamp": fmt_ts(now - 300.0 + j as f64), "pad": pad})).unwrap();
            }
            writeln!(
                f,
                "{}",
                json!({"type": "assistant", "timestamp": fmt_ts(now - 10.0), "message": {"stop_reason": "end_turn", "content": [{"type": "text", "text": "done"}]}})
            )
            .unwrap();
        }
        let run_path = subs.join("agent-run0.jsonl");
        fs::write(
            &run_path,
            format!(
                "{}\n",
                json!({
                    "type": "user",
                    "timestamp": fmt_ts(now - 20.0),
                    "toolUseResult": {"backgroundTaskId": "b_run_tail"},
                    "message": {"content": [{"type": "tool_result"}]}
                })
            ),
        )
        .unwrap();

        let mut k = Knobs::of(&Settings::empty());
        k.shell_search_max = 64;
        let mut census = Census {
            procs: Some((
                Instant::now(),
                Arc::new(BTreeMap::from([(
                    "sess-hr".to_owned(),
                    BTreeMap::from([(
                        "b_run_tail".to_owned(),
                        Shell { pids: vec![41], started: Some(now - 20.0), ..Shell::default() },
                    )]),
                )])),
            )),
            ..Census::default()
        };
        // Populate `self.tails` via `is_running`, just like `count()` and `helper_door_rows()` do.
        assert_eq!(census.is_running(&sess, "run0", &run_path, None, &k).map(|r| r.0), Some(true));
        let running_set = BTreeSet::from([run_path.clone()]);
        let mut why = Map::new();
        let m1 = fleetd_infra::proc::thread_read_mark();
        let held1 = census.holders(&sess, now, &running_set, None, &k, &mut why).unwrap_or_else(|Unread(w)| panic!("{w}")).unwrap();
        let read_tail_shell = fleetd_infra::proc::thread_read_delta(m1).expect("delta");
        assert!(held1.is_empty(), "running subagent's shell is not a finished holder");
        assert!(
            read_tail_shell < 128 * 1024,
            "holders() must resolve running subagent's tail shell without scanning 20 finished transcripts (< 128 KiB), read {read_tail_shell} B"
        );
        // When `run0` finishes while `b_run_tail` stays live, cached owner attributes it immediately.
        fs::write(subs.join("agent-run0.meta.json"), json!({"finished": true}).to_string()).unwrap();
        let m2 = fleetd_infra::proc::thread_read_mark();
        let held2 = census.holders(&sess, now, &BTreeSet::new(), None, &k, &mut why).unwrap_or_else(|Unread(w)| panic!("{w}")).unwrap();
        let read_after_fin = fleetd_infra::proc::thread_read_delta(m2).expect("delta");
        assert_eq!(held2.get(&run_path), Some(&vec!["b_run_tail".to_owned()]));
        assert!(read_after_fin < 64 * 1024, "cached owner must attribute after finish (< 64 KiB), read {read_after_fin} B");

        // Aged parent-owned shell (>= YOUNG_S) alongside a running subagent settles and caches in `owners`.
        let run2 = subs.join("agent-run2.jsonl");
        fs::write(&run2, format!("{}\n", json!({"type": "user", "timestamp": fmt_ts(now - 200.0), "message": {"content": "working"}}))).unwrap();
        census.procs = Some((
            Instant::now(),
            Arc::new(BTreeMap::from([(
                "sess-hr".to_owned(),
                BTreeMap::from([(
                    "b_old_parent".to_owned(),
                    Shell { pids: vec![42], started: Some(now - 120.0), ..Shell::default() },
                )]),
            )])),
        ));
        let run2_set = BTreeSet::from([run2.clone()]);
        let _ = census.holders(&sess, now, &run2_set, None, &k, &mut why).unwrap_or_else(|Unread(w)| panic!("{w}")).unwrap();
        let m3 = fleetd_infra::proc::thread_read_mark();
        for _ in 0..3 {
            let h = census.holders(&sess, now, &run2_set, None, &k, &mut why).unwrap_or_else(|Unread(w)| panic!("{w}")).unwrap();
            assert!(h.is_empty());
        }
        let read_repeat = fleetd_infra::proc::thread_read_delta(m3).expect("delta");
        assert!(
            census.owners.get(&(sess.clone(), "b_old_parent".to_owned())) == Some(&PathBuf::new()),
            "aged parent shell must cache parent ownership in self.owners"
        );
        assert!(read_repeat < 64 * 1024, "repeated holders() on aged parent shell must hit owners cache (< 64 KiB), read {read_repeat} B");
        let _ = fs::remove_dir_all(&dir);
    }

    // danger: stuck: a Claude helper stopped by TaskStop in the parent transcript keeps holding a free-place slot until age-out; SendMessage revives it.
    #[test]
    fn taskstop_in_parent_ends_claude_helper_and_send_message_revives_it() {
        use std::io::Write as _;

        let root = std::env::temp_dir().join(format!("fleet-census-t15336-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-ts");
        let sub = sess.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-ts.jsonl");
        fs::write(&parent, "").unwrap();

        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let ts = |off: f64| fleetd_seats::record::epoch_ts(now + off).unwrap();
        let brief = json!({"type": "user", "timestamp": ts(-60.0), "message": {"role": "user", "content": "Work task/25336"}});
        let work = json!({"type": "assistant", "timestamp": ts(-50.0), "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "b1", "name": "Bash", "input": {"command": "ls"}}]}});
        for id in ["h_ts", "h_qk"] {
            fs::write(sub.join(format!("agent-{id}.meta.json")), json!({"description": id}).to_string()).unwrap();
            fs::write(sub.join(format!("agent-{id}.jsonl")), format!("{brief}\n{work}\n")).unwrap();
        }

        let payload = json!({"session_id": "sess-ts", "transcript_path": parent});
        let mut k = Knobs::of(&Settings::empty()).reserve_off();
        k.stop_statuses = ["completed", "failed", "killed", "stopped"].map(String::from).to_vec();
        let mut c = Census::default();

        // Refused TaskStop leaves both helpers live.
        let refused = format!(
            "{}\n{}\n",
            json!({"type": "assistant", "timestamp": ts(-40.0), "message": {"role": "assistant", "content": [{"type": "tool_use", "id": "r1", "name": "TaskStop", "input": {"task_id": "h_ts"}}]}}),
            json!({"type": "user", "timestamp": ts(-40.0), "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "r1", "is_error": true, "content": "Permission denied for TaskStop"}]}}),
        );
        fs::write(&parent, &refused).unwrap();
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(2));

        // Succeeded TaskStop (toolUseResult) for h_ts + attachment queued_command killed for h_qk -> 0 live.
        let mut pf = fs::OpenOptions::new().append(true).open(&parent).unwrap();
        writeln!(
            pf,
            "{}",
            json!({"type": "user", "timestamp": ts(-30.0), "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "ok1", "content": "Successfully stopped task: h_ts"}]}, "toolUseResult": {"message": "Successfully stopped task: h_ts", "task_id": "h_ts", "task_type": "local_agent"}})
        )
        .unwrap();
        writeln!(
            pf,
            "{}",
            json!({"type": "attachment", "timestamp": ts(-30.0), "attachment": {"type": "queued_command", "prompt": "<task-notification>\n<task-id>h_qk</task-id>\n<status>killed</status>\n</task-notification>"}})
        )
        .unwrap();
        drop(pf);
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(0), "stopped helpers must not count live");

        // SendMessage revives h_ts (newer timestamp > -30.0) -> 1 live.
        let mut hf = fs::OpenOptions::new().append(true).open(sub.join("agent-h_ts.jsonl")).unwrap();
        writeln!(hf, "{}", json!({"type": "user", "timestamp": ts(-10.0), "message": {"role": "user", "content": "Resume work"}})).unwrap();
        drop(hf);
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(1), "SendMessage must revive stopped helper");

        let _ = fs::remove_dir_all(&root);
    }

    // danger: stuck: a helper whose background command started >64 KiB back must still count live+waiting in Census
    // across end_turn via the shared incremental BgStartStore (no wider tail), and release incrementally on append.
    #[test]
    fn bg_start_beyond_64k_holds_in_census_and_releases_incrementally() {
        use std::io::Write as _;

        let root = std::env::temp_dir().join(format!("fleet-census-bg64-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-bg64");
        let sub = sess.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-bg64.jsonl");
        fs::write(&parent, "").unwrap();

        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs_f64();
        let ts = |off: f64| fleetd_infra::time::epoch_ts((now + off) as i64);
        let pad = "q".repeat(3800);
        let filler: String = (0..32)
            .map(|i| format!("{}\n", json!({"type": "assistant", "timestamp": ts(-90.0 + i as f64 * 0.5), "pad": pad})))
            .collect();
        assert!(filler.len() > 120 * 1024);

        let helper_path = sub.join("agent-h_far.jsonl");
        fs::write(
            &helper_path,
            format!(
                "{}\n{}\n{filler}{}\n",
                json!({"type": "user", "timestamp": ts(-150.0), "message": {"role": "user", "content": "Work task/25336"}}),
                json!({"type": "user", "timestamp": ts(-140.0), "toolUseResult": {"backgroundTaskId": "bg_far_1"}, "message": {"role": "user", "content": [{"type": "tool_result", "tool_use_id": "t1", "content": "running"}]}}),
                json!({"type": "assistant", "timestamp": ts(-20.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Waiting"}]}}),
            ),
        )
        .unwrap();

        let payload = json!({"session_id": "sess-bg64", "transcript_path": parent});
        let mut k = Knobs::of(&Settings::empty()).reserve_off();
        k.tail_bytes = 65_536;
        let mut c = Census { procs: Some((Instant::now(), Arc::new(BTreeMap::new()))), ..Census::default() };

        let got = c.live(&payload, None, now, &k);
        assert_eq!(got["live"], json!(1), "helper with >64 KiB open bg start must hold live: {got}");
        assert_eq!(got["parts"]["waiting"], json!(1), "must count as waiting: {got}");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("h_far"), Some(&Some(true)));
        let door = c.helper_door_rows(&sess, now, &k).unwrap();
        assert!(
            door.iter().any(|(id, _, v)| id == "h_far" && matches!(v, HelperVerdict::Runs(Runs::Working))),
            "helper_door_rows must report h_far running: {door:?}"
        );

        // Append <task-notification> + end_turn: must advance incrementally (no full >120 KiB re-read) and release.
        let mut hf = fs::OpenOptions::new().append(true).open(&helper_path).unwrap();
        writeln!(
            hf,
            "{}\n{}",
            json!({"type": "user", "timestamp": ts(-10.0), "message": {"role": "user", "content": "<task-notification><task-id>bg_far_1</task-id><status>completed</status></task-notification>"}}),
            json!({"type": "assistant", "timestamp": ts(-5.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "All done"}]}}),
        )
        .unwrap();
        drop(hf);

        let r0 = fleetd_infra::proc::thread_read_bytes().unwrap_or(0);
        let after = c.live(&payload, None, now, &k);
        let delta = fleetd_infra::proc::thread_read_bytes().unwrap_or(0).saturating_sub(r0);
        assert_eq!(after["live"], json!(0), "helper must release once <task-notification> arrives: {after}");
        assert!(delta < 32 * 1024, "incremental append must not re-read >120 KiB file (read {delta} B)");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("h_far"), Some(&Some(false)));

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_finished_flag_at_a_pause_holds_until_the_parent_hears_the_end() {
        use std::io::Write as _;
        use std::time::Duration;

        let root = std::env::temp_dir().join(format!(
            "fleet-census-pause-15336-{}-{}",
            std::process::id(),
            SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-pause");
        let sub = sess.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-pause.jsonl");

        let now = fleetd_infra::time::now_epoch();
        let ts = |off: f64| fleetd_seats::record::epoch_ts(now + off).unwrap();
        let line = |v: Value| format!("{v}\n");
        let ended = line(json!({
            "type": "assistant",
            "timestamp": ts(-5.0),
            "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "Wait"}]}
        }));
        let brief = line(json!({
            "type": "user",
            "timestamp": ts(-90.0),
            "message": {"role": "user", "content": "Work task/25336"}
        }));
        let note = |id: &str, extra: &str, at: f64| {
            line(json!({
                "type": "user",
                "timestamp": ts(at),
                "message": {"role": "user", "content": format!("<task-notification><task-id>{id}</task-id><status>completed</status>{extra}</task-notification>")}
            }))
        };
        let paused = "<note>This agent stopped with background work of its own still running. It may resume on its own.</note>";

        fs::write(&parent, note("waits", paused, -5.0) + &note("done", "", -5.0)).unwrap();
        let tx = |id: &str| sub.join(format!("agent-{id}.jsonl"));
        for id in ["waits", "done", "unsaid"] {
            fs::write(tx(id), brief.clone() + &ended).unwrap();
            fs::write(sub.join(format!("agent-{id}.meta.json")), json!({"description": id, "finished": true}).to_string()).unwrap();
        }

        let stop = fleetd_seats::helperdoor::StopSettings::default();
        let runs_door = |id: &str, stop: &fleetd_seats::helperdoor::StopSettings| {
            fleetd_seats::helperdoor::claude_helper_running_with(&sub, id, &tx(id), stop, Some(Instant::now() + Duration::from_secs(5)))
        };
        let payload = json!({"session_id": "sess-pause", "transcript_path": parent});
        let k = Knobs::of(&Settings::empty()).reserve_off();
        let mut c = Census { procs: Some((Instant::now(), Arc::new(BTreeMap::new()))), ..Census::default() };

        // Both helperdoor and Census agree: paused helper holds despite finished:true; done/unsaid are gone.
        assert_eq!(runs_door("waits", &stop), Some(true), "door: paused over its own command");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("waits"), Some(&Some(true)), "census.running: paused over its own command");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("done"), Some(&Some(false)), "census.running: done");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("unsaid"), Some(&Some(false)), "census.running: unsaid");
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(1), "census.live: paused helper counts live");
        let door = c.helper_door_rows(&sess, now, &k).unwrap();
        assert!(
            door.iter().any(|(id, _, v)| id == "waits" && matches!(v, HelperVerdict::Runs(Runs::Working))),
            "census.helper_door_rows must hold paused helper: {door:?}"
        );
        assert!(
            door.iter().any(|(id, _, v)| id == "done" && *v == HelperVerdict::Ended),
            "census.helper_door_rows: done must be Ended: {door:?}"
        );
        let carried = c.helper_door_rows_mode(&sess, now, &k, true).unwrap();
        assert!(
            carried.iter().any(|(id, _, v)| id == "waits" && matches!(v, HelperVerdict::Runs(Runs::Working))),
            "carried age-capped census must hold recent paused helper: {carried:?}"
        );

        // Past live_max_age_s: a pause nobody ends is let go by both door and Census.
        // Backdate the paused transcript by 60 s instead of using live_max_age_s = 0.0, so a coarse fs mtime tick never races `now`.
        let old_at = std::time::SystemTime::now() - Duration::from_secs(60);
        fs::OpenOptions::new().write(true).open(tx("waits")).unwrap().set_modified(old_at).unwrap();
        let old_stop = fleetd_seats::helperdoor::StopSettings { live_max_age_s: 1.0, ..stop.clone() };
        let old_k = Knobs { live_max_age_s: 1.0, ..k.clone() };
        assert_eq!(runs_door("waits", &old_stop), Some(false), "door: let go at live_max_age_s");
        assert_eq!(c.is_running(&sess, "waits", &tx("waits"), None, &old_k).map(|r| r.0), Some(false), "census.is_running: let go at live_max_age_s");
        assert_eq!(c.live(&payload, None, now, &old_k)["live"], json!(0), "census.live: let go at live_max_age_s");

        // Parent hears the real end notification: both door and Census release immediately on the next call.
        let mut parent_file = fs::OpenOptions::new().append(true).open(&parent).unwrap();
        parent_file.write_all(note("waits", "", -2.0).as_bytes()).unwrap();
        drop(parent_file);
        assert_eq!(runs_door("waits", &stop), Some(false), "door: the parent heard the end");
        assert_eq!(c.running(&payload, now, &k).unwrap().get("waits"), Some(&Some(false)), "census.running: the parent heard the end");
        assert_eq!(c.live(&payload, None, now, &k)["live"], json!(0), "census.live: the parent heard the end");
        let door_after = c.helper_door_rows(&sess, now, &k).unwrap();
        assert!(
            door_after.iter().any(|(id, _, v)| id == "waits" && *v == HelperVerdict::Ended),
            "census.helper_door_rows: released once parent heard the end: {door_after:?}"
        );

        // Shared Census isolation: an age-capped pass (`age_cap = true`) settling an old open-`tool_use` helper as
        // `Ended` must NOT poison `self.settled` for a subsequent restart-door pass (`age_cap = false`, `Runs::Silent`).
        let silent_tx = sub.join("agent-silent.jsonl");
        let open_tool = line(json!({
            "type": "assistant",
            "timestamp": ts(-20_000.0),
            "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "t9", "name": "Bash", "input": {"command": "git push"}}]}
        }));
        fs::write(&silent_tx, &open_tool).unwrap();
        fs::write(sub.join("agent-silent.meta.json"), json!({"description": "silent prompt"}).to_string()).unwrap();
        let future_now = now + k.live_max_age_s + 3600.0;
        let carried_old = c.helper_door_rows_mode(&sess, future_now, &k, true).unwrap();
        assert!(
            carried_old.iter().any(|(id, _, v)| id == "silent" && *v == HelperVerdict::Ended),
            "age-capped pass must return Ended without opening: {carried_old:?}"
        );
        let door_old = c.helper_door_rows_mode(&sess, future_now, &k, false).unwrap();
        assert!(
            door_old.iter().any(|(id, _, v)| id == "silent" && matches!(v, HelperVerdict::Runs(Runs::Silent))),
            "shared Census must not poison restart-door Runs::Silent after age-capped pass: {door_old:?}"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[cfg(target_os = "linux")]
    // danger: stuck: Census holds private ParentStopStore and BgStartStore separate from helperdoor's process-wide caches, double-scanning up to 64 MiB parent transcripts per seat in planner-seatlive and re-scanning cold in every lane-fill-nudge / lane-end Census::default().
    #[test]
    fn census_shares_parent_stop_and_bg_start_caches_with_helperdoor() {
        use std::io::Write as _;
        use std::time::Duration;

        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let root = std::env::temp_dir().join(format!("fleet-census-shared-stop-bg-{}-{stamp}", std::process::id()));
        let (sess, parent) = (root.join("sess-shared"), root.join("sess-shared.jsonl"));
        let sub = sess.join("subagents");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&sub).unwrap();
        let now = fleetd_infra::time::now_epoch();
        let ts = |off: f64| fleetd_seats::record::epoch_ts(now + off).unwrap();

        // Build a 6 MiB parent transcript so cold re-scans stand out clearly over small metadata/tail reads.
        let mut pfile = fs::File::create(&parent).unwrap();
        let pad = "p".repeat(3800);
        for i in 0..1600 {
            let line = format!(
                "{}\n",
                json!({"type": "assistant", "timestamp": ts(-600.0 + (i as f64) * 0.2), "message": {"content": pad}})
            );
            pfile.write_all(line.as_bytes()).unwrap();
        }
        drop(pfile);

        // 1. Finished subagent whose `finished: true` meta triggers `paused_for_own_work_at` (warms helperdoor::PARENT_STOP_CACHE).
        let done_tx = sub.join("agent-done1.jsonl");
        fs::write(&done_tx, format!("{}\n", json!({"type": "assistant", "timestamp": ts(-500.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "ok"}]}}))).unwrap();
        fs::write(sub.join("agent-done1.meta.json"), json!({"finished": true}).to_string()).unwrap();

        // 2. Live subagent whose `is_running_at` checks `notified_until` on the same parent.
        let live_tx = sub.join("agent-live1.jsonl");
        fs::write(&live_tx, format!("{}\n", json!({"type": "assistant", "timestamp": ts(-500.0), "message": {"role": "assistant", "stop_reason": "tool_use", "content": [{"type": "tool_use", "id": "u1", "name": "Bash", "input": {"command": "echo hi"}}]}}))).unwrap();

        // 3. Ended subagent > 2 MiB with background start near byte 0 (triggers open_bg_shells past 64 KiB tail).
        let bg_tx = sub.join("agent-bg1.jsonl");
        let mut bfile = fs::File::create(&bg_tx).unwrap();
        let bg_start = format!("{}\n", json!({"type": "user", "timestamp": ts(-500.0), "toolUseResult": {"backgroundTaskId": "bg-42"}, "message": {"content": [{"type": "tool_result"}]}}));
        bfile.write_all(bg_start.as_bytes()).unwrap();
        for _ in 0..600 {
            let line = format!("{}\n", json!({"type": "assistant", "timestamp": ts(-400.0), "message": {"content": pad}}));
            bfile.write_all(line.as_bytes()).unwrap();
        }
        let bg_end = format!("{}\n", json!({"type": "assistant", "timestamp": ts(-300.0), "message": {"role": "assistant", "stop_reason": "end_turn", "content": [{"type": "text", "text": "waiting"}]}}));
        bfile.write_all(bg_end.as_bytes()).unwrap();
        drop(bfile);

        // Settle all files past the 2 s racy-clean window so caches may hold them, matching done1's `-500s` mtime
        // so `paused_for_own_work_at` covers down to `ts(-500.0)` just as `live1`'s `notified_until` does.
        let past_done = std::time::SystemTime::now() - Duration::from_secs(500);
        for p in [&done_tx, &sub.join("agent-done1.meta.json")] {
            fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(past_done).unwrap();
        }
        let past = std::time::SystemTime::now() - Duration::from_secs(10);
        for p in [&parent, &live_tx, &bg_tx] {
            fs::OpenOptions::new().write(true).open(p).unwrap().set_modified(past).unwrap();
        }

        let mut k = Knobs::of(&Settings::empty()).reserve_off();
        k.shell_snapshot_s = 60.0;
        let payload = json!({"session_id": "sess-shared", "transcript_path": parent.to_string_lossy()});

        // Warm helperdoor::PARENT_STOP_CACHE via `paused_for_own_work_at` (done1) and BG_START_CACHE via Census 1 (bg1).
        let mut c1 = Census { procs: Some((Instant::now(), Arc::new(BTreeMap::new()))), ..Census::default() };
        assert_eq!(c1.is_running_at(&sess, "done1", &done_tx, None, Some(now), true, true, true, &k, None).map(|r| r.0), Some(false));
        assert_eq!(c1.is_running_at(&sess, "bg1", &bg_tx, None, Some(now), true, true, true, &k, None).map(|r| r.0), Some(true));

        // Now measure rchar across (a) c1 checking live1 (`notified_until` on the already-warm parent) and
        // (b) a fresh Census::default() (as lane-fill-nudge / lane-end / helper_census construct) running `live()`.
        let r0 = fleetd_infra::proc::thread_read_bytes().expect("rchar");
        assert_eq!(c1.is_running_at(&sess, "live1", &live_tx, None, Some(now), true, true, true, &k, None).map(|r| r.0), Some(true));
        let mut c2 = Census { procs: Some((Instant::now(), Arc::new(BTreeMap::new()))), ..Census::default() };
        assert_eq!(c2.live(&payload, None, now, &k)["live"], json!(2));
        let delta = fleetd_infra::proc::thread_read_bytes().expect("rchar").saturating_sub(r0);
        assert!(
            delta < 256 * 1024,
            "shared ParentStopStore + BgStartStore must avoid re-scanning 6 MiB parent / 2 MiB child across helperdoor & fresh Census (< 256 KiB), read {delta} B"
        );

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_walks_serve_two_censuses_one_walk() {
        let root = std::env::temp_dir().join(format!("fleet-census-sharedwalk-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sub = root.join("sess-sw/subagents");
        fs::create_dir_all(&sub).unwrap();
        fs::write(root.join("sess-sw.jsonl"), "").unwrap();
        fs::write(sub.join("agent-h.jsonl"), "{\"type\":\"user\",\"timestamp\":\"2020-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Work\"}}\n").unwrap();
        let k = Knobs::of(&Settings::empty()).reserve_off();
        let p = json!({"session_id": "sess-sw", "transcript_path": root.join("sess-sw.jsonl")});
        let now = fleetd_infra::time::UtcTimestamp::now().unwrap().as_unix_f64();
        let (mut a, mut b) = (Census::default().with_shared_walks(), Census::default().with_shared_walks());
        SHARED_WALK_WALKS.store(0, std::sync::atomic::Ordering::Relaxed);
        let first = a.live(&p, None, now, &k);
        assert_eq!((SHARED_WALK_WALKS.load(std::sync::atomic::Ordering::Relaxed), first["live"].as_i64()), (1, Some(1)));
        assert_eq!(b.live(&p, None, now, &k), first, "two consumers inside the window get identical census results");
        assert_eq!(SHARED_WALK_WALKS.load(std::sync::atomic::Ordering::Relaxed), 1, "the second census walked nothing");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn shared_walks_miss_when_a_watched_file_changes() {
        use std::io::Write;
        let root = std::env::temp_dir().join(format!("fleet-census-sharedwalk-stamps-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let sess = root.join("sess-sw2");
        let sub = sess.join("subagents");
        fs::create_dir_all(&sub).unwrap();
        let parent = root.join("sess-sw2.jsonl");
        fs::write(&parent, "").unwrap();
        let child = sub.join("agent-h.jsonl");
        fs::write(&child, "{\"type\":\"user\",\"timestamp\":\"2020-01-01T00:00:00Z\",\"message\":{\"role\":\"user\",\"content\":\"Work\"}}\n").unwrap();
        let meta = sub.join("agent-h.meta.json");
        let sig = 42u64;
        let census = Census::default();
        let keep = || shared_walk_keep(&sess, &child, true, sig, (true, false, Vec::new()), &census);
        let append = |p: &Path, line: &str| {
            fs::OpenOptions::new().append(true).open(p).unwrap().write_all(line.as_bytes()).unwrap();
        };
        keep();
        assert!(shared_walk_get(&sess, &child, true, sig).is_some(), "unchanged watch: the kept verdict stands");
        append(&parent, "{\"type\":\"user\"}\n");
        assert!(shared_walk_get(&sess, &child, true, sig).is_none(), "the parent transcript gained a line: the kept verdict is stale");
        keep();
        assert!(shared_walk_get(&sess, &child, true, sig).is_some(), "re-kept after the walk: the verdict stands again");
        append(&child, "{\"type\":\"assistant\"}\n");
        assert!(shared_walk_get(&sess, &child, true, sig).is_none(), "the transcript itself gained a line: stale too");
        keep();
        fs::write(&meta, "{\"finished\":true}\n").unwrap();
        assert!(shared_walk_get(&sess, &child, true, sig).is_none(), "the finished record appeared beside it: the stop is seen at once");
        let _ = fs::remove_dir_all(&root);
    }
}

