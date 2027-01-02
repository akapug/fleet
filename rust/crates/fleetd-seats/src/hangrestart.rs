//! THE HANG SENSOR'S REMEDY ACTS.

use serde_json::Value;
use std::collections::BTreeMap;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::health_read::{main_thread, thread_sample};
use crate::wake::relaunch::stat_info;

/// One living process running under the CLI process, recorded for evidence and the keeper's row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ChildProc {
    pub(crate) pid: u32,
    pub(crate) born: u64,
    pub(crate) comm: String,
    pub(crate) ticks: u64,
}

/// One look at a CLI process, what runs under it and what its conversation holds.
#[derive(Debug, Clone)]
pub(crate) struct Still {
    pub(crate) pid: i64,
    pub(crate) born: u64,
    pub(crate) at: f64,
    ticks: u64,
    sleeps: u64,
    io: String,
    /// {pid: ChildProc} of every living process under it (best-effort; never vetoes hang proof).
    pub(crate) below: BTreeMap<u32, ChildProc>,
    /// {file: (bytes, written)} of the conversation and of each helper's.
    files: BTreeMap<PathBuf, (u64, SystemTime)>,
}

fn io_of(proc: &Path, pid: i64) -> Result<String, String> {
    std::fs::read_to_string(proc.join(pid.to_string()).join("io")) // fail-open-allow: unread is an Err, which ends nothing
        .map_err(|e| format!("the io counters of pid {pid} did not read ({e})"))
}

/// Best-effort snapshot of living processes under `pid`; transient children that exit mid-read are skipped so a
/// disappearing child never blocks a hang proof.
fn below(proc: &Path, pid: i64) -> BTreeMap<u32, ChildProc> {
    let mut found = BTreeMap::new();
    let mut ask = vec![pid];
    while let Some(parent) = ask.pop() {
        // fail-open-allow: below is informational for evidence and the keeper row, never a veto on hang proof.
        let Ok(tasks) = std::fs::read_dir(proc.join(parent.to_string()).join("task")) else { continue };
        for task in tasks.flatten() {
            // fail-open-allow: below is informational for evidence and keeper row; a transient child exiting never vetoes hang proof
            let Ok(listed) = std::fs::read_to_string(task.path().join("children")) else { continue };
            for child in listed.split_whitespace().filter_map(|w| w.parse::<u32>().ok()) {
                if found.contains_key(&child) { continue; }
                let Ok((state, born)) = stat_info(proc, child as i32) else { continue };
                if state == "Z" { continue; }
                // fail-open-allow: below is informational for evidence and keeper row; unread comm falls back to "?"
                let comm = std::fs::read_to_string(proc.join(child.to_string()).join("comm"))
                    .ok()
                    .map(|s| s.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| "?".to_owned());
                let ticks = ticks_of(proc, i64::from(child));
                found.insert(child, ChildProc { pid: child, born, comm, ticks });
                ask.push(i64::from(child));
            }
        }
    }
    found
}

/// The cpu ticks of a whole process (every thread), best-effort for informational child listings.
fn ticks_of(proc: &Path, pid: i64) -> u64 {
    let task = proc.join(pid.to_string()).join("task");
    let Ok(threads) = std::fs::read_dir(task) else { return 0 };
    threads
        .flatten()
        .filter_map(|t| t.file_name().to_str()?.parse().ok())
        .filter_map(|tid| thread_sample(proc, pid, tid))
        .map(|(ticks, _)| ticks)
        .sum()
}

/// Format living child commands under a hung CLI for the keeper's row, bounded so it stays readable.
pub(crate) fn describe_below(below: &BTreeMap<u32, ChildProc>) -> String {
    if below.is_empty() {
        return String::new();
    }
    const LIMIT: usize = 8;
    let mut names: Vec<String> = below
        .values()
        .take(LIMIT)
        .map(|c| format!("{} (pid {})", c.comm, c.pid))
        .collect();
    if below.len() > LIMIT {
        names.push(format!("and {} more", below.len() - LIMIT));
    }
    let noun = if below.len() == 1 { "command was" } else { "commands were" };
    format!("; {} {noun} cut: {}", below.len(), names.join(", "))
}

/// The conversation and every helper's file beside it.
fn files(transcript: &Path) -> Result<BTreeMap<PathBuf, (u64, SystemTime)>, String> {
    let mark = |p: &Path| std::fs::metadata(p).and_then(|m| Ok((m.len(), m.modified()?)));
    let mut out = BTreeMap::new();
    out.insert(transcript.to_owned(), mark(transcript).map_err(|e| format!("its conversation file did not read ({e})"))?);
    let mut dirs = vec![transcript.with_extension("").join("subagents")];
    while let Some(dir) = dirs.pop() {
        let entries = match std::fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(format!("its helpers' files did not read ({e})")),
        };
        for entry in entries {
            let path = entry.map_err(|e| format!("its helpers' files did not read ({e})"))?.path();
            if path.is_dir() {
                dirs.push(path);
            } else {
                let got = mark(&path).map_err(|e| format!("a helper's file did not read ({e})"))?;
                out.insert(path, got);
            }
        }
    }
    Ok(out)
}

pub(crate) fn look(proc: &Path, pid: i64, born: u64, transcript: &Path, at: f64) -> Result<Still, String> {
    if !matches!(stat_info(proc, pid as i32), Ok((state, start)) if state != "Z" && start == born) {
        return Err(format!("pid {pid} is not the process it was"));
    }
    let (tid, _) = main_thread(proc, pid);
    let (ticks, sleeps) = thread_sample(proc, pid, tid).ok_or_else(|| format!("its main thread (pid {pid} tid {tid}) did not read"))?;
    Ok(Still { pid, born, at, ticks, sleeps, io: io_of(proc, pid)?, below: below(proc, pid), files: files(transcript)? })
}

/// What shows that the program itself works, between two looks; None is a hung one.
/// Processes below `pid` do not veto the proof (agents hold live `fleet chat wait` children even when hung).
pub(crate) fn moved(a: &Still, b: &Still, cpu_share: f64, min_sleeps_per_s: f64) -> Option<String> {
    if (a.pid, a.born) != (b.pid, b.born) {
        return Some("its process is another one".into());
    }
    if a.io != b.io {
        return Some("its own io counters moved".into());
    }
    if a.files != b.files {
        return Some("its conversation or a helper's file was written".into());
    }
    let elapsed = (b.at - a.at).max(f64::EPSILON);
    // USER_HZ is 100 on every Linux ABI fleet runs.
    let share = b.ticks.saturating_sub(a.ticks) as f64 / 100.0 / elapsed;
    let sleeps = b.sleeps.saturating_sub(a.sleeps) as f64 / elapsed;
    (share <= cpu_share || sleeps >= min_sleeps_per_s).then(|| format!("its main thread ran {:.0}% of a core with {sleeps:.2} sleeps/s", share * 100.0))
}

/// What a process moved, of its `/proc/PID/io`: the bytes. Not syscr and syscw: the debugger's attach restarts a read()
/// a thread waits in (a file watcher's on inotify), one more call and no byte.
fn bytes_moved(io: &str) -> Vec<&str> {
    io.lines().filter(|l| ["rchar:", "wchar:", "read_bytes:", "write_bytes:"].iter().any(|k| l.starts_with(k))).collect()
}

/// Post-evidence check right before `SIGTERM`: verifies `(pid, born)`, the bytes moved, `files`, and that voluntary sleeps over
/// the proof window stayed below `min_sleeps_per_s`, without re-checking CPU share (since `gdb -p` freezes all threads
/// for up to 10 s during evidence collection, adding wall time with zero CPU ticks).
pub(crate) fn moved_after_evidence(proof_start: &Still, before_evidence: &Still, last: &Still, min_sleeps_per_s: f64) -> Option<String> {
    if (before_evidence.pid, before_evidence.born) != (last.pid, last.born) {
        return Some("its process is another one".into());
    }
    if bytes_moved(&before_evidence.io) != bytes_moved(&last.io) {
        return Some("its own io counters moved".into());
    }
    if before_evidence.files != last.files {
        return Some("its conversation or a helper's file was written".into());
    }
    let elapsed = (last.at - proof_start.at).max(f64::EPSILON);
    let sleeps = last.sleeps.saturating_sub(proof_start.sleeps) as f64 / elapsed;
    (sleeps >= min_sleeps_per_s).then(|| format!("its main thread slept {sleeps:.2} times/s"))
}

/// Whether a person's turn stands in the conversation's end, dated at or after `since`. A file that does not read says yes.
pub(crate) fn person_typed_since(transcript: &Path, since: f64) -> bool {
    let tail = || -> std::io::Result<Vec<u8>> {
        // fail-open-allow: a conversation that does not read counts as a person's turn, which ends nothing.
        let mut f = std::fs::File::open(transcript)?;
        let len = f.metadata()?.len();
        f.seek(SeekFrom::Start(len.saturating_sub(1 << 20)))?;
        let mut out = Vec::new();
        f.take(1 << 20).read_to_end(&mut out)?;
        Ok(out)
    };
    let Ok(bytes) = tail() else { return true };
    String::from_utf8_lossy(&bytes).lines().filter(|l| l.contains("\"human\"")).filter_map(|l| serde_json::from_str::<Value>(l).ok()).any(|d| {
        let human = ["/origin/kind", "/attachment/origin/kind", "/turnOrigin"].iter().any(|at| d.pointer(at).and_then(Value::as_str) == Some("human"));
        human && crate::fold::epoch_ms(d.get("timestamp").and_then(Value::as_str)) as f64 / 1000.0 >= since
    })
}

/// What is kept of a hung program before it is ended: time, program, counters, threads, and a stack if a debugger is here
/// and answers in 10 s. Never a memory dump (it holds logins), and no frame's arguments.
pub(crate) fn keep_evidence(dir: &Path, seat: &str, proc: &Path, seen: &Still, since: f64) -> Result<PathBuf, String> {
    let root = proc.join(seen.pid.to_string());
    let program = std::fs::read_link(root.join("exe")).map_or_else(|e| format!("unread ({e})"), |p| p.display().to_string());
    let mut said = format!("seat {seat}\nhung since (epoch s) {since:.0}\nwritten (epoch s) {:.0}\npid {} start {}\nprogram {program}\n\nio\n{}\nunder it (pid start comm ticks)\n", seen.at, seen.pid, seen.born, seen.io);
    for child in seen.below.values() {
        said.push_str(&format!("{} {} {} {}\n", child.pid, child.born, child.comm, child.ticks));
    }
    said.push_str("\nthreads (tid name ticks sleeps)\n");
    for task in std::fs::read_dir(root.join("task")).into_iter().flatten().flatten() {
        let Some(tid) = task.file_name().to_str().and_then(|t| t.parse::<i64>().ok()) else { continue };
        // fail-open-allow: evidence, not a verdict: a thread that does not read is listed blank.
        let comm = std::fs::read_to_string(task.path().join("comm")).unwrap_or_default();
        let (ticks, sleeps) = thread_sample(proc, seen.pid, tid).unwrap_or_default();
        said.push_str(&format!("{tid} {} {ticks} {sleeps}\n", comm.trim()));
    }
    if proc == Path::new("/proc") {
        let stack = std::process::Command::new("timeout")
            .args(["-s", "KILL", "10", "gdb", "--batch", "--nx", "-iex", "set debuginfod enabled off", "-ex", "set print frame-arguments none", "-ex", "thread apply all bt", "-p", &seen.pid.to_string()])
            .stdin(std::process::Stdio::null())
            .output();
        match stack {
            Ok(out) if out.status.success() => said.push_str(&format!("\nstack\n{}", String::from_utf8_lossy(&out.stdout))),
            _ => said.push_str("\nstack: no debugger answered in 10 s\n"),
        }
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let path = dir.join(format!("{seat}-{:.0}.txt", seen.at));
    fleetd_infra::fs::replace_atomic(&path, said.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())?;
    Ok(path)
}

/// When this seat was last restarted as hung; kept beside the fleet's other state so a restarted fleetd still counts it.
pub(crate) fn last_restart(state_root: &Path, seat: &str) -> Result<Option<f64>, String> {
    Ok(restarts(state_root)?.get(seat).copied())
}

fn restarts(state_root: &Path) -> Result<BTreeMap<String, f64>, String> {
    read_map(state_root, RESTARTS).map_err(|e| format!("the record of hang restarts did not read ({e})"))
}

const RESTARTS: &str = ".state/hang-restarts.json";
const OWED: &str = ".state/hang-owed.json";

fn read_map<T: serde::de::DeserializeOwned>(state_root: &Path, file: &str) -> Result<BTreeMap<String, T>, String> {
    match fleetd_infra::fs::read_regular(&state_root.join(file)) {
        Ok(bytes) => serde_json::from_slice(&bytes).map_err(|e| e.to_string()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(e) => Err(e.to_string()),
    }
}

fn write_map<T: serde::Serialize>(state_root: &Path, file: &str, all: &BTreeMap<String, T>) -> Result<(), String> {
    std::fs::create_dir_all(state_root.join(".state")).map_err(|e| e.to_string())?;
    fleetd_infra::fs::replace_atomic(&state_root.join(file), &serde_json::to_vec(all).map_err(|e| e.to_string())?, fleetd_infra::fs::ReplaceOptions { mode: 0o600 }).map_err(|e| e.to_string())
}

/// The keeper's row of a rescue whose end has begun, kept until it is sent: a server that stops between the end and the
/// start leaves it to the next one, which sends it once the seat runs again.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct Owed {
    /// When the end began (epoch seconds).
    pub(crate) at: f64,
    /// The process that was to be ended: while it runs, nothing was.
    pub(crate) old: (i32, u64),
    /// The server that ends it; its own thread sends the row.
    pub(crate) server: u32,
    pub(crate) who: Option<String>,
    pub(crate) key: String,
    /// The row's words before and after "restarted HH:MM".
    pub(crate) hung: String,
    pub(crate) tail: String,
}

impl Owed {
    pub(crate) fn row(&self, restarted: &str) -> String {
        format!("{}, restarted {restarted}, {}", self.hung, self.tail)
    }
}

/// Every row still owed; a record that does not read owes nothing.
pub(crate) fn owed(state_root: &Path) -> BTreeMap<String, Owed> {
    read_map(state_root, OWED).unwrap_or_default()
}

/// Keep (Some) or settle (None) the row owed about `seat`. The server's threads take turns.
pub(crate) fn owe(state_root: &Path, seat: &str, row: Option<&Owed>) -> Result<(), String> {
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = TURN.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
    let mut all: BTreeMap<String, Owed> = read_map(state_root, OWED).unwrap_or_default();
    match row {
        Some(row) => drop(all.insert(seat.to_owned(), row.clone())),
        None => drop(all.remove(seat)),
    }
    write_map(state_root, OWED, &all)
}

pub(crate) fn note_restart(state_root: &Path, seat: &str, at: f64) -> Result<(), String> {
    let mut all = restarts(state_root)?;
    all.insert(seat.to_owned(), at);
    write_map(state_root, RESTARTS, &all)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use crate::testwait::until;
    use std::process::{Child, Command, Stdio};

    struct Toy(Child);
    impl Drop for Toy {
        fn drop(&mut self) {
            let _ = fleetd_infra::proc::signal_group(self.0.id() as i32, fleetd_infra::proc::SIGKILL);
            let _ = self.0.wait();
        }
    }

    // danger: lost-data: a program that works hard is ended and its turn is lost.
    /// Red both ways with a toy process: the one that only spins (with or without a busy child below it) is hung; the one
    /// that spins and writes, the one whose helper's file is written and the one that waits are not.
    #[test]
    fn only_a_spin_with_nothing_moving_is_called_hung() {
        use std::os::unix::process::CommandExt;
        let dir = std::env::temp_dir().join(format!("g5-hangrestart-proof-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let helpers = dir.join("s/subagents");
        std::fs::create_dir_all(&helpers).unwrap();
        let transcript = dir.join("s.jsonl");
        std::fs::write(&transcript, "{}\n").unwrap();
        let proc = Path::new("/proc");
        let proof = |script: &str, meanwhile: &dyn Fn()| {
            let toy = Toy(Command::new("/bin/sh").args(["-c", script]).stdin(Stdio::null()).process_group(0).spawn().unwrap());
            let pid = i64::from(toy.0.id());
            // Waits on the work done, never on time: the toy has used cpu (or waited), and its child stands.
            until("the toy has got going", || {
                let worked = thread_sample(proc, pid, pid).is_some_and(|(ticks, sleeps)| ticks >= 10 || sleeps >= 5);
                worked && (!script.contains('&') || !below(proc, pid).is_empty())
            });
            let born = stat_info(proc, pid as i32).unwrap().1;
            let now = || fleetd_infra::time::now_epoch();
            let a = look(proc, pid, born, &transcript, now()).unwrap();
            meanwhile();
            let (ticks, sleeps) = thread_sample(proc, pid, pid).unwrap();
            until("the toy has worked or waited on", || thread_sample(proc, pid, pid).is_some_and(|(t, v)| t >= ticks + 100 || v >= sleeps + 10));
            // A proof of one second: at the product's 1 sleep a second a full box's few chance sleeps read as work (job_c3ba5efe6533bebddceb4cab).
            moved(&a, &look(proc, pid, born, &transcript, now()).unwrap(), 0.2, 30.0)
        };
        assert_eq!(proof("while :; do :; done", &|| ()), None, "a spin with nothing moving is hung");
        let writes = proof("while :; do echo >/dev/null; done", &|| ());
        assert_eq!(writes.as_deref(), Some("its own io counters moved"));
        let child = proof("sh -c 'while :; do :; done' & while :; do :; done", &|| ());
        assert_eq!(child, None, "a busy child below a hung parent must not veto hang proof");
        let helper = proof("while :; do :; done", &|| std::fs::write(helpers.join("agent-a.jsonl"), "{}\n").unwrap());
        assert_eq!(helper.as_deref(), Some("its conversation or a helper's file was written"), "an idle main with a busy helper is not hung");
        assert!(proof("while :; do sleep 0.1; done", &|| ()).is_some(), "a program that waits is not hung");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_persons_turn_is_seen_by_its_date_and_an_unread_file_counts_as_one() {
        let dir = std::env::temp_dir().join(format!("g5-hangrestart-person-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let t = dir.join("s.jsonl");
        std::fs::write(&t, "{\"type\":\"user\",\"origin\":{\"kind\":\"human\"},\"timestamp\":\"2026-12-25T19:00:00.000Z\"}\n").unwrap();
        let at = crate::fold::epoch_ms(Some("2026-12-25T19:00:00.000Z")) as f64 / 1000.0;
        assert!(person_typed_since(&t, at - 1.0));
        assert!(!person_typed_since(&t, at + 1.0));
        assert!(person_typed_since(&dir.join("none"), at));
        let _ = std::fs::remove_dir_all(&dir);

        // Post-evidence check tolerates gdb's ptrace wall pause (zero added CPU ticks) while still aborting on io or sleep jumps.
        let mk = |at: f64, ticks: u64, sleeps: u64, io: &str| Still {
            pid: 99, born: 1000, at, ticks, sleeps, io: io.into(), below: BTreeMap::new(), files: BTreeMap::new(),
        };
        let start = mk(1000.0, 0, 0, "rchar: 10\n");
        let before = mk(1060.0, 5900, 0, "rchar: 10\n");
        let after_gdb = mk(1070.0, 5900, 0, "rchar: 10\n");
        assert!(moved(&start, &after_gdb, 0.9, 1.0).is_some(), "full moved() would falsely abort after a 10s gdb pause");
        assert_eq!(moved_after_evidence(&start, &before, &after_gdb, 1.0), None, "moved_after_evidence must survive gdb's ptrace pause");
        assert_eq!(moved_after_evidence(&start, &before, &mk(1070.0, 5900, 0, "rchar: 20\n"), 1.0).as_deref(), Some("its own io counters moved"));
        assert!(moved_after_evidence(&start, &before, &mk(1070.0, 5900, 100, "rchar: 10\n"), 1.0).is_some());
        // The attach restarts a waited read(): one more call, the same bytes.
        for (after, said) in [("rchar: 10\nsyscr: 8\n", None), ("rchar: 11\nsyscr: 8\n", Some("its own io counters moved"))] {
            let (start, before) = (mk(1000.0, 0, 0, "rchar: 10\nsyscr: 7\n"), mk(1060.0, 5900, 0, "rchar: 10\nsyscr: 7\n"));
            assert_eq!(moved_after_evidence(&start, &before, &mk(1070.0, 5900, 0, after), 1.0).as_deref(), said, "{after}");
        }
        let mut kids = BTreeMap::new();
        kids.insert(10, ChildProc { pid: 10, born: 1, comm: "fleet".into(), ticks: 5 });
        assert_eq!(describe_below(&kids), "; 1 command was cut: fleet (pid 10)");
        kids.insert(20, ChildProc { pid: 20, born: 2, comm: "sh".into(), ticks: 9 });
        assert_eq!(describe_below(&kids), "; 2 commands were cut: fleet (pid 10), sh (pid 20)");
    }
}
