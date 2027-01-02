//! What Fleet's own computer is for, chosen with one word: "fab init-local --as hub|both|node" (docs/which-computer.md).
//! One setting (SETTING) says which word stands and what jobs may have here; admission reads it live (JobEngine). Beside it
//! stand a few files for the user's own systemd, which hold what agents start in their shells, and Fab's jobs, to a limit:
//! no file is written over that somebody else put there, and "--as none" takes all of it away.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};

pub(crate) const SETTING: &str = "placement.this_computer";
/// The slice fabd runs its own computer's jobs in (engine::local_scope).
pub(crate) const JOBS_SLICE: &str = "fablocal.slice";
/// The engine's word to its local executor: the threads all jobs here share. Never handed on to the job.
pub(crate) const THREADS_ENV: &str = "FAB_INTERNAL_JOB_THREADS";
const FILE: &str = "60-fleet-this-computer.conf";
const MARK: &str = "# fab init-local --as ";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Word { Hub, Both, Node }

impl Word {
    pub(crate) fn of(s: &str) -> Option<Self> { serde_json::from_value(json!(s)).ok() }
    pub(crate) fn as_str(self) -> &'static str { match self { Self::Hub => "hub", Self::Both => "both", Self::Node => "node" } }
}

/// The setting's value. Under "both": how many jobs at once, the threads they share, the memory all of them hold together,
/// and the memory that must be free beside a job's own when it starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Choice {
    #[serde(rename = "as")] pub word: Word,
    #[serde(default, skip_serializing_if = "Option::is_none")] pub jobs: Option<Jobs>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Jobs { pub at_once: u32, pub threads: u32, pub memory_gb: u64, pub free_gb: u64 }

impl Jobs { pub(crate) fn each_gb(&self) -> u64 { (self.memory_gb / u64::from(self.at_once.max(1))).max(1) } }

/// Judge a value of SETTING; null is no choice.
pub(crate) fn parse(v: &Value) -> Result<Option<Choice>, String> {
    if v.is_null() { return Ok(None); }
    let c: Choice = serde_json::from_value(v.clone()).map_err(|e| format!("policy.{SETTING} is what fab init-local --as writes: {e}"))?;
    match (&c.word, &c.jobs) {
        (Word::Both, Some(j)) if j.at_once > 0 && j.threads > 0 && j.memory_gb > 0 => Ok(Some(c)),
        (Word::Both, _) => Err(format!("policy.{SETTING}: \"both\" needs jobs with at_once, threads and memory_gb of at least 1")),
        (_, None) => Ok(Some(c)),
        _ => Err(format!("policy.{SETTING}: only \"both\" has jobs")),
    }
}

/// How a computer is shared between Fleet with its agents and what they start: whole GB, by one rule for every size.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Share {
    pub memory_gb: u64,
    /// What agents start in their own shells, all agents together, and one command or one window of them.
    pub shells_gb: u64,
    pub call_gb: u64,
    /// Fleet, the window host, the agent programs and Linux: what no limit gives away.
    pub rest_gb: u64,
    /// The most that Fab's jobs may have beside those two.
    pub most_gb: u64,
    pub jobs: Jobs,
}

/// Three eighths of the memory for the agents' shells; five sixteenths, 10 GB at most, stay; the jobs have what is
/// left, five twelfths at most. With 32 GB: 12, 10 and 10; with 48 the jobs have 20. A four-thread share can fit
/// two jobs of two threads when each still has 10 GB. Other shares keep one job per four threads.
pub(crate) fn share(memory_gb: f64, threads: u32) -> Share {
    let all = (memory_gb.max(0.0) / 4.0).ceil() as u64 * 4;   // as sold: 31.2 is 32
    let (shells_gb, rest_gb) = (all * 3 / 8, (all * 5 / 16).min(10));
    let most_gb = all - shells_gb - rest_gb;
    let (threads, memory_gb) = ((threads / 2).max(1), (all * 5 / 12).min(most_gb).max(1));
    let at_once = slots_for(threads, memory_gb);
    Share { memory_gb: all, shells_gb, call_gb: (shells_gb * 2 / 3).clamp(1, 12), rest_gb, most_gb, jobs: Jobs { at_once, threads, memory_gb, free_gb: (all / 4).clamp(3, 8) } }
}

fn slots_for(threads: u32, memory_gb: u64) -> u32 {
    let slots = if threads == 4 { 2 } else { threads / 4 };
    slots.min(u32::try_from(memory_gb / 10).unwrap_or(u32::MAX)).max(1)
}

impl Jobs {
    pub(crate) fn set_budget(&mut self, gb: u64) {
        self.memory_gb = gb;
        // Only the new second slot depends on the override. Never turn an existing single
        // slot into two just because the user asked for more memory for that job.
        if self.threads == 4 {
            self.at_once = self.at_once.min(slots_for(self.threads, gb));
        }
    }
}

impl Share {
    /// Three fifths of the rest are for Fleet's server, tmux and Orca.
    pub(crate) fn kept_gb(&self) -> u64 { self.rest_gb * 3 / 5 }
}

fn gb(bytes: u64) -> String { format!("{:.1}", bytes as f64 / crate::BYTES_PER_GIB as f64) }

fn elsewhere(project: &str) -> String {
    let project = if project.is_empty() { "PROJECT" } else { project };
    format!("let another computer run it (fab node add NAME --ssh USER@ADDRESS --project {project}; docs/more-machines.md), or push the branch and let your code host run it")
}

/// Why this computer takes no job at all, for a person who asked one (`pinned`: for this computer only); None under "both".
pub(crate) fn takes_none(c: &Choice, project: &str, pinned: bool) -> Option<String> {
    let what = match c.word {
        Word::Both => return None,
        Word::Hub => "This computer is for Fleet and its agents only (fab init-local --as hub), so it runs no jobs",
        Word::Node => "This computer runs the jobs of another Fleet (fab init-local --as node), so its own Fab runs none",
    };
    let why = if pinned { "this one names it as the only place to run. Ways on: name none (leave out --host)" } else { "no other computer is here for this one. Ways on: run it in your own shell if it is small" };
    Some(format!("{what}, and {why}, {}. Or let jobs run here, behind the agents: fab init-local --as both", elsewhere(project)))
}

/// Why a job that names this much memory can never start here.
pub(crate) fn too_big(j: &Jobs, asked: u64, project: &str) -> Option<String> {
    (asked > j.each_gb() * crate::BYTES_PER_GIB).then(|| format!(
        "This job asks for {} GB of memory, and a job on this computer has {} at most, so that the agents keep theirs. To change the total shared by all jobs: fab init-local --as both --jobs-memory GB (it says how much can be given). Or {}.",
        gb(asked), j.each_gb(), elsewhere(project)))
}

/// Why a job waits now. `live`: the jobs here beside it. `need`: its known memory, 0 unknown. `free`: what Linux says is
/// available, None unread: then it starts, for its own limit holds whatever is free.
pub(crate) fn waits(j: &Jobs, live: &[String], need: u64, free: Option<u64>) -> Option<String> {
    if live.len() >= j.at_once as usize {
        return Some(format!("this computer runs {} at a time beside its agents, and {} runs now ({SETTING})", if j.at_once == 1 { "one job".to_owned() } else { format!("{} jobs", j.at_once) }, live.join(", ")));
    }
    let need = need.min(j.each_gb() * crate::BYTES_PER_GIB);
    let keep = j.free_gb * crate::BYTES_PER_GIB;
    free.filter(|&f| f < keep.saturating_add(need)).map(|f| format!(
        "this computer has {} GB free: it starts a job when {} stay free for the agents beside the {} this one needs ({SETTING})", gb(f), j.free_gb, gb(need)))
}

/// The first `threads` of `cpus` taken as whole cores, so that no job shares a core with an agent: 0, 4, 1, 5 where 0 and 4 are
/// the two threads of one core. A CPU whose twins do not read counts as a core of its own.
pub(crate) fn whole_cores(cpus: &[u32], threads: usize, sys: &Path) -> Vec<u32> {
    let mut out: Vec<u32> = Vec::new();
    for &c in cpus {
        if out.len() >= threads { break; }
        if out.contains(&c) { continue; }
        let twins = fleetd_infra::fs::read_regular(&sys.join(format!("cpu{c}/topology/thread_siblings_list"))).ok()
            .and_then(|b| fleetd_infra::isolation::parse_cpu_list(&String::from_utf8_lossy(&b)).ok()).unwrap_or_default();
        out.push(c);
        out.extend(twins.into_iter().filter(|t| *t != c && cpus.contains(t)));
    }
    out.truncate(threads.max(1));
    out
}

/// MemAvailable now, in bytes.
pub(crate) fn free_now() -> Option<u64> {
    let raw = fleetd_infra::fs::read_regular(Path::new("/proc/meminfo")).ok()?;
    String::from_utf8_lossy(&raw).lines().find_map(|l| l.strip_prefix("MemAvailable:")?.split_whitespace().next()?.parse::<u64>().ok())?.checked_mul(1024)
}

/// What the monitor of a finished job says when the kernel ended part of it for want of memory: from its own group's events.
pub(crate) fn ran_out(group: &Path) -> Option<String> {
    let read = |name: &str| fleetd_infra::fs::read_regular(&group.join(name)).ok().map(|b| String::from_utf8_lossy(&b).into_owned());
    let ended: u64 = read("memory.events")?.lines().find_map(|l| l.strip_prefix("oom_kill ")?.trim().parse().ok())?;
    (ended > 0).then(|| {
        let held = read("memory.max").and_then(|m| m.trim().parse().ok()).map_or_else(String::new, |m: u64| format!(" It is held to {} GB here, so that nothing else suffers.", gb(m)));
        format!("fab: this job ran out of memory, and the system ended {ended} of its programs.{held} To change the total shared by all jobs: fab init-local --as both --jobs-memory GB. Or {}.", elsewhere(""))
    })
}

/// The files of a word: folder and text. A slice's limits hold everything in it together. Where each thing runs: a
/// tmux window in agents-tools.slice; a command of an agent that may do anything in its seat's agents-NAME.slice
/// (hub_compute.scope "limits"); an Orca window in orca_ptys_ID.slice, which no file name reaches before it is
/// there, so Orca is asked by its own words for the one window, and for all of them every slice gets the limit but
/// those known to hold something else; Fleet's server, tmux and Orca itself in app.slice.
fn files(word: Word, s: &Share, jobs: Option<&Jobs>) -> Vec<(&'static str, String)> {
    let mut out = Vec::new();
    if word == Word::Node { return out; }
    let call = s.call_gb;
    out.push(("fleet-call-.scope.d", format!("# One command of an agent (a test, a build, a browser). Past its memory the kernel ends it, and the agent hears of it and works on.\n[Scope]\nMemoryMax={call}G\nMemorySwapMax=0\n")));
    out.push(("fleet-tmux-.scope.d", format!("# tmux itself, and all windows with it where tmux gives them no group of their own.\n[Scope]\nMemoryMax={}G\nMemorySwapMax=0\n", s.shells_gb)));
    out.push(("agents.slice.d", format!("# What all agents start, together.\n[Slice]\nMemoryMax={}G\n", s.shells_gb)));
    out.push(("agents-.slice.d", "# On a busy processor an agent has five times the part of what agents start.\n[Slice]\nCPUWeight=20\n".to_owned()));
    out.push(("agents-tools.slice.d", "# The agents' windows.\n[Slice]\nCPUWeight=100\n".to_owned()));
    for windows in WINDOWS {
        out.push((windows, format!("# An agent's window: past its memory the kernel ends the biggest program in it.\n[Scope]\nMemoryMax={call}G\nMemorySwapMax=0\n")));
    }
    out.push(("slice.d", format!("# All of Orca's windows together (and any slice that names no limit of its own).\n[Slice]\nMemoryMax={}G\nMemorySwapMax=0\n", s.shells_gb)));
    for other in NOT_WINDOWS { out.push((other, "# Not one of Orca's: no limit.\n[Slice]\nMemoryMax=infinity\nMemorySwapMax=infinity\n".to_owned())); }
    out.push(("orca-serve.service.d", format!("# Orca's own limit for each of its windows, from its next start on.\n[Service]\nEnvironment=ORCA_TERMINAL_MEMORY_MAX={call}G ORCA_TERMINAL_MEMORY_SWAP_MAX=0\n")));
    out.push(("scope.d", "# A program that runs out of memory ends alone, not the window or the job with it.\n[Scope]\nOOMPolicy=continue\n".to_owned()));
    out.push(("app.slice.d", format!("# Fleet's server, tmux and Orca keep this much (when an administrator lets this user keep any), and no limit holds all of them.\n[Slice]\nMemoryLow={}G\nMemoryMax=infinity\nMemorySwapMax=infinity\n", s.kept_gb())));
    if let Some(j) = jobs {
        out.push(("fablocal.slice.d", format!("# Fab's jobs together: only the processor time that nobody else wants, and the disk last (when an administrator lets this user weigh it).\n[Slice]\nMemoryMax={}G\nMemorySwapMax=0\nCPUWeight=idle\nIOWeight=1\n", j.memory_gb)));
    }
    out
}

/// A window of tmux, before and after the tier guard moves it to agents.slice.
const WINDOWS: [&str; 2] = ["tmux-spawn-.scope.d", "fleet-escape-.scope.d"];
/// Slices that "slice.d" must not hold: the person's own programs, Fleet's residents, jobs of another Fleet (node_runner.rs).
const NOT_WINDOWS: [&str; 7] = ["-.slice.d", "user.slice.d", "session.slice.d", "background.slice.d", "app-.slice.d", "fleet.slice.d", "fab.slice.d"];
const FOLDERS: [&str; 19] = ["slice.d", NOT_WINDOWS[0], NOT_WINDOWS[1], NOT_WINDOWS[2], NOT_WINDOWS[3], NOT_WINDOWS[4], NOT_WINDOWS[5], NOT_WINDOWS[6], "fleet-call-.scope.d", "fleet-tmux-.scope.d", "agents.slice.d", "agents-.slice.d", "agents-tools.slice.d", WINDOWS[0], WINDOWS[1], "orca-serve.service.d", "scope.d", "app.slice.d", "fablocal.slice.d"];

/// systemd reads these files in the order of their names, whatever folder they are in, and "50-" are the limits a program names
/// for its own scope: those count before what is said here of every scope or slice, and after what is said of one kind.
fn file_of(folder: &str) -> &'static str { if matches!(folder, "scope.d" | "slice.d") { "40-fleet-this-computer.conf" } else { FILE } }

/// What only an administrator can set, as lines to type: a user's own systemd weighs no disk and keeps no memory unless the
/// system's lets it. None: it is set, or there is no systemd to ask.
pub(crate) fn root_lines(uid: u32, s: &Share, cgroup: &Path) -> Option<Vec<String>> {
    let user = cgroup.join(format!("user.slice/user-{uid}.slice/user@{uid}.service"));
    let read = |p: PathBuf| fleetd_infra::fs::read_regular(&p).ok().map(|b| String::from_utf8_lossy(&b).trim().to_owned());
    let has = read(user.join("cgroup.controllers"))?;
    if has.split_whitespace().any(|c| c == "io") && read(user.join("memory.low")).is_some_and(|low| low != "0") { return None; }
    let low = s.kept_gb();
    let line = |text: String, at: String| format!("  printf '{text}' | sudo install -D -m 644 /dev/stdin /etc/systemd/system/{at}.d/60-fleet.conf");
    Some(vec![
        format!("More, if you like, for somebody who may use sudo here: these lines keep {low} GB for Fleet and one for Linux itself (your sign-in over ssh) whatever else runs, and let jobs wait behind the agents at the disk. They count after a restart of the computer."),
        line("[Slice]\\nMemoryLow=1G\\n".to_owned(), "system.slice".to_owned()),
        line(format!("[Slice]\\nMemoryLow={low}G\\n"), "user.slice".to_owned()),
        line(format!("[Slice]\\nMemoryLow={low}G\\n"), format!("user-{uid}.slice")),
        line(format!("[Service]\\nMemoryLow={low}G\\nDelegate=cpu cpuset io memory pids\\n"), format!("user@{uid}.service")),
    ])
}

pub(crate) fn units_dir() -> Option<PathBuf> {
    let config = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from).filter(|p| p.is_absolute());
    config.or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".config"))).map(|c| c.join("systemd/user"))
}

fn ours(path: &Path) -> std::io::Result<Option<String>> {
    match fleetd_infra::fs::read_regular(path) {
        Ok(b) => { let t = String::from_utf8_lossy(&b).into_owned(); Ok(t.starts_with(MARK).then_some(t)) }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Some(String::new())),
        Err(e) => Err(e),
    }
}

/// Write the files `word` needs and take this program's others away; what somebody else put beside them stays and is named.
/// (whether anything changed, what is said of it)
// writes: limits for the user's own systemd (~/.config/systemd/user/*.d/60-fleet-this-computer.conf); asked fab init-local --as
pub(crate) fn lay(dir: &Path, word: Option<Word>, s: &Share, jobs: Option<&Jobs>) -> Result<(bool, Vec<String>), String> {
    let want = word.map_or_else(Vec::new, |w| files(w, s, jobs));
    let (mut changed, mut said) = (false, Vec::new());
    for folder in FOLDERS {
        let (at, path) = (dir.join(folder), dir.join(folder).join(file_of(folder)));
        let err = |e: std::io::Error| format!("{}: {e}", path.display());
        let text = want.iter().find(|(f, _)| *f == folder).map(|(_, t)| format!("{MARK}{} wrote this; --as none takes it away.\n{t}", word.map_or("none", Word::as_str)));
        match (ours(&path).map_err(err)?, text) {
            (None, _) => said.push(format!("{} is not from this command and stays as it is", path.display())),
            (Some(is), Some(text)) if is != text => {
                std::fs::create_dir_all(&at).map_err(err)?;
                fleetd_infra::fs::replace_atomic(&path, text.as_bytes(), fleetd_infra::fs::ReplaceOptions { mode: 0o644 }).map_err(|e| format!("{}: {e}", path.display()))?;
                changed = true;
            }
            (Some(is), None) if !is.is_empty() => {
                std::fs::remove_file(&path).map_err(err)?;
                let _ = std::fs::remove_dir(&at);
                changed = true;
            }
            _ => {}
        }
        // Somebody's own lines for the same thing: systemd reads the files in the order of their names, the last one counts.
        for other in std::fs::read_dir(&at).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.extension().is_some_and(|x| x == "conf") && *p != path) {
            said.push(format!("{} was there before and stays{}", other.display(), if other.file_name().is_some_and(|n| n > std::ffi::OsStr::new(file_of(folder))) { "; where the two differ, it counts" } else { "" }));
        }
    }
    Ok((changed, said))
}

/// What stands, in words for a person.
pub(crate) fn stands(c: Option<&Choice>) -> String {
    let Some(c) = c else { return "No word stands for this computer: Fab runs jobs here with no limit of their own beside the agents. Choose: fab init-local --as hub, both or node.".to_owned() };
    match (&c.word, &c.jobs) {
        (Word::Both, Some(j)) => format!("This computer is both: home of Fleet and its agents, and jobs run here behind them: {} at a time, {} GB of memory and {} threads at most, only on processor time nobody else wants, and none is started that would leave less than {} GB free.",
            if j.at_once == 1 { "one".to_owned() } else { format!("{} jobs", j.at_once) }, j.memory_gb, j.threads, j.free_gb),
        (Word::Node, _) => "This computer is a node: it runs the jobs of another Fleet, and its own Fab runs none.".to_owned(),
        _ => "This computer is a hub: home of Fleet and its agents. No job runs here; one that has no other computer is refused at once.".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// danger: refusal: the rule gives the agents or the jobs nothing, or gives away more than there is.
    #[test]
    fn the_rule_leaves_every_part_something_on_every_size() {
        let of = |gb: f64, threads| { let s = share(gb, threads); (s.memory_gb, s.shells_gb, s.rest_gb, s.jobs) };
        assert_eq!(of(31.2, 8), (32, 12, 10, Jobs { at_once: 1, threads: 4, memory_gb: 10, free_gb: 8 }));
        assert_eq!(share(28.0, 8).jobs.at_once, 1);
        assert_eq!(share(44.0, 8).jobs.at_once, 1);
        assert_eq!(share(48.0, 6).jobs.at_once, 1);
        assert_eq!(share(48.0, 12).jobs.at_once, 1);
        assert_eq!(of(46.9, 8), (48, 18, 10, Jobs { at_once: 2, threads: 4, memory_gb: 20, free_gb: 8 }));
        assert_eq!(of(62.7, 8), (64, 24, 10, Jobs { at_once: 2, threads: 4, memory_gb: 26, free_gb: 8 }));
        assert_eq!(of(15.5, 4), (16, 6, 5, Jobs { at_once: 1, threads: 2, memory_gb: 5, free_gb: 4 }));
        assert_eq!(share(125.6, 48).jobs, Jobs { at_once: 5, threads: 24, memory_gb: 53, free_gb: 8 });
        assert_eq!([31.2, 46.9, 62.7].map(|gb| share(gb, 8).call_gb), [8, 12, 12]);
        for gb in 4..600 { for threads in [1, 2, 4, 8, 64] {
            let s = share(f64::from(gb), threads);
            assert!(s.shells_gb > 0 && s.rest_gb > 0 && s.jobs.at_once > 0 && s.jobs.threads > 0 && s.jobs.each_gb() > 0, "{gb} {threads}: {s:?}");
            assert!(s.shells_gb + s.rest_gb + s.jobs.memory_gb <= s.memory_gb && s.jobs.memory_gb <= s.most_gb, "{gb} {threads}: {s:?}");
            assert!(parse(&json!(Choice { word: Word::Both, jobs: Some(s.jobs) })).unwrap().is_some());
        } }
    }

    /// danger: refusal: a computer refuses or starves every job, or starts one on the agents' memory.
    #[test]
    fn a_job_starts_only_beside_the_agents_share() {
        let g = crate::BYTES_PER_GIB;
        let j = Jobs { at_once: 1, threads: 4, memory_gb: 10, free_gb: 8 };
        assert_eq!(waits(&j, &[], 6 * g, Some(14 * g)), None);
        assert!(waits(&j, &[], 6 * g, Some(14 * g - 1)).unwrap().contains("8 stay free"));
        assert!(waits(&j, &["job_1".to_owned()], 0, Some(99 * g)).unwrap().contains("job_1 runs now"));
        assert_eq!(waits(&j, &[], 90 * g, Some(18 * g)), None, "a need learned elsewhere counts as the most it can have here");
        assert_eq!(waits(&j, &[], 6 * g, None), None, "unread");
        assert_eq!(too_big(&j, 10 * g, "p"), None);
        let said = too_big(&j, 18 * g, "shop").unwrap();
        assert!(said.contains("--jobs-memory") && said.contains("--project shop"), "{said}");
        for bad in [json!("both"), json!({ "as": "both" }), json!({ "as": "hub", "jobs": { "at_once": 1, "threads": 1, "memory_gb": 1, "free_gb": 1 } }), json!({ "as": "all" }),
            json!({ "as": "both", "jobs": { "at_once": 0, "threads": 1, "memory_gb": 1, "free_gb": 1 } })] { assert!(parse(&bad).is_err(), "{bad}"); }
    }

    /// danger: refusal: jobs get one thread of every core, and each agent shares its core with a job.
    #[test]
    fn jobs_get_whole_cores_and_the_agents_the_others() {
        let sys = std::env::temp_dir().join(format!("fab-cores-{}", std::process::id()));
        let all: Vec<u32> = (0..8).collect();
        assert_eq!(whole_cores(&all, 4, &sys), [0, 1, 2, 3], "no twins said");
        for c in 0..8u32 {
            let at = sys.join(format!("cpu{c}/topology"));
            std::fs::create_dir_all(&at).unwrap();
            std::fs::write(at.join("thread_siblings_list"), format!("{},{}\n", c % 4, c % 4 + 4)).unwrap();
        }
        assert_eq!(whole_cores(&all, 4, &sys), [0, 4, 1, 5]);
        assert_eq!((whole_cores(&all, 3, &sys).len(), whole_cores(&all, 99, &sys).len(), whole_cores(&[2, 3], 4, &sys)), (3, 8, vec![2, 3]));
        std::fs::remove_dir_all(&sys).unwrap();
    }

    /// danger: lost-data: a file somebody wrote by hand is replaced or taken away.
    #[test]
    fn the_files_of_a_word_come_and_go_and_a_persons_own_stays() {
        let dir = std::env::temp_dir().join(format!("fab-this-computer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let own = dir.join("fablocal.slice.d").join(FILE);
        std::fs::create_dir_all(own.parent().unwrap()).unwrap();
        std::fs::write(&own, "[Slice]\nMemoryMax=3G\n").unwrap();
        std::fs::create_dir_all(dir.join("agents.slice.d")).unwrap();
        std::fs::write(dir.join("agents.slice.d/90-mine.conf"), "[Slice]\n").unwrap();
        let s = share(31.2, 8);
        let (changed, said) = lay(&dir, Some(Word::Both), &s, Some(&s.jobs)).unwrap();
        assert!(changed && said.len() == 2 && said.iter().any(|l| l.contains("90-mine.conf") && l.contains("it counts")), "{said:?}");
        assert_eq!(std::fs::read_to_string(&own).unwrap(), "[Slice]\nMemoryMax=3G\n");
        assert!(std::fs::read_to_string(dir.join("agents.slice.d").join(FILE)).unwrap().contains("MemoryMax=12G"));
        assert!(!lay(&dir, Some(Word::Both), &s, Some(&s.jobs)).unwrap().0, "said again it changes nothing");
        assert!(lay(&dir, Some(Word::Hub), &s, None).unwrap().0);
        assert!(dir.join("scope.d/40-fleet-this-computer.conf").exists() && dir.join("slice.d/40-fleet-this-computer.conf").exists() && dir.join("orca-serve.service.d").join(FILE).exists());
        assert!(lay(&dir, None, &s, None).unwrap().0);
        assert!(own.exists() && dir.join("agents.slice.d/90-mine.conf").exists() && !dir.join("agents.slice.d").join(FILE).exists());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
