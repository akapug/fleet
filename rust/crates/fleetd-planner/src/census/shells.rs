use super::census::*;

/// One live background shell of a session: its holders and when the earliest started.
#[derive(Clone, Debug, Default)]
pub struct Shell {
    pub pids: Vec<i64>,
    pub started: Option<f64>,
    /// The task's output file: when it was last written is when the task last printed.
    pub output: PathBuf,
}

/// {session id: {shell id: Shell}}: the process table's task-output holders by session.
pub(super) type Holders = BTreeMap<String, BTreeMap<String, Shell>>;

#[derive(Default)]
pub(super) struct SharedHolders {
    pub(super) last: Option<(Instant, Arc<Holders>)>,
    pub(super) told: HashMap<i64, Told>,
}

pub(super) static SHARED_HOLDERS: OnceLock<Mutex<SharedHolders>> = OnceLock::new();

#[cfg(test)]
impl Census {
    /// Backdate both this census's cached holders snapshot and the process-wide shared holders snapshot by `by`,
    /// so tests can exercise the 2 s door window vs 15 s memo window without sleeping.
    pub(crate) fn age_holders(&mut self, by: std::time::Duration) {
        if let Some((at, _)) = self.procs.as_mut() {
            if let Some(older) = at.checked_sub(by) {
                *at = older;
            }
        }
        let mut shared = SHARED_HOLDERS.get_or_init(Mutex::default).lock().unwrap_or_else(|p| p.into_inner());
        if let Some((at, _)) = shared.last.as_mut() {
            if let Some(older) = at.checked_sub(by) {
                *at = older;
            }
        }
    }
}

/// The newest pass over /proc, for every census of this process, and what it learned of each command line. The
/// front holds four censuses (the spawn door's and the slots writer's, a rest's, a relaunch's, the team page's);
/// each took its own pass. The lock is held through a pass, so readers that find it past the window together wait
/// for one.
pub(super) fn shared_holders(window_s: f64) -> std::io::Result<(Instant, Arc<Holders>)> {
    let mut shared = SHARED_HOLDERS.get_or_init(Mutex::default).lock().unwrap_or_else(|p| p.into_inner());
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
pub(super) type Image = (String, String, String, String);

/// What the holders pass asks of a command line, kept for the image it was read from.
pub(super) struct Told {
    pub(super) image: Image,
    pub(super) sleeps: bool,
    pub(super) wraps: bool,
}

/// The fields of one `/proc/<pid>/stat` line a holders pass reads.
pub(super) struct Line {
    pub(super) parent: Option<i64>,
    pub(super) started: Option<f64>,
    /// None where the line does not say where the argv sits: that command line is read at every pass.
    pub(super) image: Option<Image>,
}

/// One pass's readings: each process's stat line at most once, and a command line only for an image not met before.
pub(super) struct Pass<'a> {
    proc: &'a Path,
    lines: HashMap<i64, Line>,
    told: &'a mut HashMap<i64, Told>,
}

impl<'a> Pass<'a> {
    pub(super) fn new(proc: &'a Path, told: &'a mut HashMap<i64, Told>) -> Self {
        Pass { proc, lines: HashMap::new(), told }
    }

    pub(super) fn line(&mut self, pid: i64) -> &Line {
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
    pub(super) fn told(&mut self, pid: i64) -> (bool, bool) {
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
    pub(super) fn idle(&mut self, pid: i64) -> Option<bool> {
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
    pub(super) fn end(self) {
        let lines = self.lines;
        self.told.retain(|pid, _| lines.contains_key(pid));
    }
}

pub(super) fn held_shell_snapshot(proc: &Path, told: &mut HashMap<i64, Told>) -> std::io::Result<Holders> {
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
pub(super) fn task_output(target: &Path) -> Option<(String, String)> {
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

pub(super) fn cmdline(proc: &Path, pid: i64) -> Option<Vec<u8>> {
    fleetd_infra::fs::read_head(&proc.join(pid.to_string()).join("cmdline"), 8192).ok()
}

/// The words a harness's shell wrapper carries in its command line.
pub(super) const WRAPPER_MARK: &[u8] = b"shell-snapshots/snapshot-bash-";

pub(super) fn is_wrapper(pid: i64, proc: &Path) -> bool {
    cmdline(proc, pid).is_some_and(|c| c.windows(WRAPPER_MARK.len()).any(|w| w == WRAPPER_MARK))
}

pub(super) fn argv_of(proc: &Path, pid: i64) -> Vec<String> {
    let words = cmdline(proc, pid).unwrap_or_default();
    words.split(|&b| b == 0).filter(|w| !w.is_empty()).map(|w| String::from_utf8_lossy(w).into_owned()).collect()
}

/// Whether `pid` runs one of `waits`, by its own words or past an interpreter's (`python3 wait.py`).
pub(super) fn waits_for_another(pid: i64, proc: &Path, waits: &[String]) -> bool {
    let argv = argv_of(proc, pid);
    (0..argv.len().min(ARGV_STARTS)).any(|at| machinewait::waits(&[argv[at..].join(" ")], waits))
}

/// `pids` and the processes under them: a wait whose output is piped or discarded holds no task file, its shell does.
pub(super) fn with_children(pids: &[i64], proc: &Path) -> Vec<i64> {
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
pub(super) fn command_of(pids: &[i64], proc: &Path) -> String {
    let argv = pids.iter().filter(|p| !is_wrapper(**p, proc)).map(|p| argv_of(proc, *p)).find(|a| !a.is_empty()).unwrap_or_default();
    argv.join(" ").chars().filter(|c| !c.is_control() && *c != '`').take(CMD_SHOWN).collect()
}
