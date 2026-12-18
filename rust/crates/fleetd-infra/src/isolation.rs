//! Linux process-group and CPU-affinity isolation primitives for job execution.
//!
//! Each `unsafe` block is scoped to a single kernel syscall (`sched_setaffinity`, `setpgid`, `kill`)
//! with explicit safety invariants so callers (`fleetd-fab`) stay `#![forbid(unsafe_code)]`.

use std::fs::File;
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

/// Whether `path` lies on a mounted cgroup v2 filesystem (read from /proc/self/mountinfo, never inferred from
/// file names: a plain directory holding files named cpu.weight or cgroup.procs is not a cgroup).
/// Off Linux there is no cgroup filesystem to be on: `Unsupported`, the answer this crate gives a kernel
/// feature it lacks (`proc.rs`'s pidfd process-group signaling), never a `false` that reads as "not a cgroup".
#[cfg(target_os = "linux")]
pub fn is_cgroup2_dir(path: &Path) -> io::Result<bool> {
    let real = std::fs::canonicalize(path)?;
    let info = std::fs::read_to_string("/proc/self/mountinfo")?;
    let mut best: Option<(usize, bool)> = None;
    for line in info.lines() {
        let fields: Vec<&str> = line.split(' ').collect();
        let (Some(mount_point), Some(sep)) = (fields.get(4), fields.iter().position(|f| *f == "-")) else {
            continue;
        };
        let Some(fstype) = fields.get(sep + 1) else {
            continue;
        };
        let mp = Path::new(mount_point);
        if real.starts_with(mp) {
            let depth = mp.components().count();
            if best.is_none_or(|(d, _)| depth >= d) {
                best = Some((depth, *fstype == "cgroup2"));
            }
        }
    }
    Ok(best.is_some_and(|(_, cg2)| cg2))
}

/// Whether `path` lies on a mounted cgroup v2 filesystem: `Unsupported` off Linux, for the reason in the
/// Linux arm's doc.
#[cfg(not(target_os = "linux"))]
pub fn is_cgroup2_dir(path: &Path) -> io::Result<bool> {
    let _ = path;
    Err(unsupported_off_linux("cgroups (cgroup v2)"))
}

/// Upper bound on parsed CPU IDs and total entries per list (well past Linux NR_CPUS and `cpu_set_t`).
const MAX_CPU_ID: u32 = 65_535;
const MAX_CPU_ENTRIES: usize = 65_536;

/// Parse a Linux CPU list (`"0-3,6,8-11"`) into a sorted, deduplicated list of CPU IDs.
pub fn parse_cpu_list(spec: &str) -> Result<Vec<u32>, String> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err("empty CPU list".to_owned());
    }
    let mut out = Vec::new();
    for part in trimmed.split(',') {
        let token = part.trim();
        if token.is_empty() {
            return Err(format!("invalid empty token in CPU list '{spec}'"));
        }
        if let Some((start_s, end_s)) = token.split_once('-') {
            let start: u32 = start_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid CPU range start in '{token}'"))?;
            let end: u32 = end_s
                .trim()
                .parse()
                .map_err(|_| format!("invalid CPU range end in '{token}'"))?;
            if start > end {
                return Err(format!("reversed CPU range '{token}'"));
            }
            if end > MAX_CPU_ID {
                return Err(format!("CPU range '{token}' exceeds limit ({MAX_CPU_ID})"));
            }
            let count = (end - start) as usize + 1;
            if out.len().saturating_add(count) > MAX_CPU_ENTRIES {
                return Err(format!("CPU list '{spec}' exceeds entry limit ({MAX_CPU_ENTRIES})"));
            }
            for cpu in start..=end {
                out.push(cpu);
            }
        } else {
            let cpu: u32 = token
                .parse()
                .map_err(|_| format!("invalid CPU id '{token}'"))?;
            if cpu > MAX_CPU_ID || out.len() >= MAX_CPU_ENTRIES {
                return Err(format!("CPU id '{token}' exceeds limit ({MAX_CPU_ID})"));
            }
            out.push(cpu);
        }
    }
    out.sort_unstable();
    out.dedup();
    Ok(out)
}

/// Read the calling process's effective allowed CPU IDs from `/proc/self/status` (`Cpus_allowed_list`).
/// Off Linux: `Unsupported`, never an empty list, so a caller cannot read "no cores" for "no such reading".
#[cfg(target_os = "linux")]
pub fn effective_cpus() -> io::Result<Vec<u32>> {
    let text = std::fs::read_to_string("/proc/self/status")?;
    let raw = text
        .lines()
        .find_map(|line| line.strip_prefix("Cpus_allowed_list:"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                "/proc/self/status missing Cpus_allowed_list",
            )
        })?;
    parse_cpu_list(raw).map_err(|msg| io::Error::new(io::ErrorKind::InvalidData, msg))
}

/// The calling process's effective allowed CPU IDs: `Unsupported` off Linux, for the reason in the
/// Linux arm's doc.
#[cfg(not(target_os = "linux"))]
pub fn effective_cpus() -> io::Result<Vec<u32>> {
    Err(unsupported_off_linux("CPU affinity (`/proc/self/status` Cpus_allowed_list)"))
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn build_cpu_set(cpus: &[u32]) -> io::Result<libc::cpu_set_t> {
    // SAFETY: `cpu_set_t` is a plain bitset struct; zero-initialization is valid and `CPU_ZERO` clears it.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is a valid, aligned `cpu_set_t`.
    unsafe { libc::CPU_ZERO(&mut set) };
    let max_cpus = std::mem::size_of::<libc::cpu_set_t>() * 8;
    for &cpu in cpus {
        let idx = cpu as usize;
        if idx >= max_cpus {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("CPU id {cpu} exceeds cpu_set_t capacity ({max_cpus})"),
            ));
        }
        // SAFETY: `idx < max_cpus` is checked above and `set` is valid.
        unsafe { libc::CPU_SET(idx, &mut set) };
    }
    Ok(set)
}

/// Configure `cmd` so the spawned child immediately enters its own process group (`setpgid(0, 0)`),
/// moves itself into the cgroup whose open `cgroup.procs` is given (writing "0" moves the writer), and
/// (when `cpus` is non-empty) has its kernel CPU affinity pinned to `cpus`, all before `exec`, so no
/// process of the job ever runs or forks outside them.
///
/// Off Linux the child still leads its own process group (`CommandExt::process_group`, std on every unix);
/// CPU pinning and a cgroup are a DOCUMENTED NO-OFF-LINUX and answer `Unsupported` instead of failing.
pub fn configure_child_isolation(
    cmd: &mut Command,
    cpus: &[u32],
    cgroup_procs: Option<File>,
) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        linux_configure_child_isolation(cmd, cpus, cgroup_procs)
    }
    #[cfg(not(target_os = "linux"))]
    {
        // A Mac has no cgroups and no `sched_setaffinity`, and neither may stop a job: a front's local
        // job runs here. `CommandExt::process_group` (std, every unix) is the portable form of the
        // `setpgid(0, 0)` this does on Linux, so the child still leads a group of its own. CPU pinning
        // is a DOCUMENTED NO-OFF-LINUX: a non-empty `cpus` or a cgroup is refused with the answer this
        // crate already gives an absent kernel feature (`io::ErrorKind::Unsupported`, `proc.rs`'s
        // "kernel lacks pidfd process-group signaling"), never silently dropped and never an error the
        // caller cannot tell from a real failure.
        if !cpus.is_empty() {
            return Err(unsupported_off_linux("CPU affinity (`sched_setaffinity`)"));
        }
        if cgroup_procs.is_some() {
            return Err(unsupported_off_linux("cgroups (`cgroup.procs`)"));
        }
        cmd.process_group(0);
        Ok(())
    }
}

/// A request this host's kernel cannot answer: the same `Unsupported` answer `proc.rs` gives a Linux
/// without pidfd process-group signaling, naming what it asked for and what it lacks.
#[cfg(not(target_os = "linux"))]
fn unsupported_off_linux(request: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::Unsupported,
        format!("{request} needs Linux; this host has no such kernel feature"),
    )
}

/// The Linux half of [`configure_child_isolation`]: the one implementation it had before the Mac split.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
fn linux_configure_child_isolation(
    cmd: &mut Command,
    cpus: &[u32],
    cgroup_procs: Option<File>,
) -> io::Result<()> {
    let procs: Option<OwnedFd> = cgroup_procs.map(OwnedFd::from);
    let maybe_set = if cpus.is_empty() {
        None
    } else {
        Some(build_cpu_set(cpus)?)
    };
    let set_size = std::mem::size_of::<libc::cpu_set_t>();
    // SAFETY: The closure runs in the child between fork and exec and invokes only async-signal-safe
    // syscalls (`setpgid`, `sched_setaffinity`) on stack-owned data with no allocations.
    unsafe {
        cmd.pre_exec(move || {
            if libc::setpgid(0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if let Some(fd) = &procs {
                let pid0 = b"0\n";
                if libc::write(fd.as_raw_fd(), pid0.as_ptr().cast(), pid0.len()) < 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            if let Some(ref set) = maybe_set {
                if libc::sched_setaffinity(0, set_size, set as *const libc::cpu_set_t) != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        });
    }
    Ok(())
}

fn pgid_kill_target(pgid: u32) -> Option<libc::pid_t> {
    let raw = libc::pid_t::try_from(pgid).ok()?;
    if raw <= 1 {
        return None;
    }
    Some(-raw)
}

/// The nice value [`background`] gives a thread: a CFS weight of 110 against a lane thread's 1024, so on a contended core a lane takes about nine tenths of it.
pub const BACKGROUND_NICE: i32 = 10;

/// Marks the calling thread as background work: work a front starts for itself (the first folds, an index build)
/// yields a contended core to the lanes that serve callers. Threads it spawns inherit it. Never for work a caller
/// waits on. A thread already nicer than this is left as it is; a refusal leaves the thread as it was.
#[allow(unsafe_code)]
pub fn background() {
    #[cfg(target_os = "linux")]
    // SAFETY: who 0 is the calling thread (Linux keeps a nice value per thread). Raising one's own nice value needs no
    // privilege, and a refusal leaves the thread as it was.
    unsafe {
        if libc::getpriority(libc::PRIO_PROCESS, 0) < BACKGROUND_NICE {
            let _ = libc::setpriority(libc::PRIO_PROCESS, 0, BACKGROUND_NICE);
        }
    }
}

/// Send `SIGKILL` to every process in process group `pgid`. Returns `Ok(())` if the group is already gone.
#[allow(unsafe_code)]
pub fn kill_process_group(pgid: u32) -> io::Result<()> {
    if pgid == 0 {
        return Ok(());
    }
    let Some(target) = pgid_kill_target(pgid) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("pgid {pgid} out of range or protected"),
        ));
    };
    // SAFETY: `kill(-pgid, SIGKILL)` with `raw > 1` targets only that process group (never `-1` or positive pids).
    let rc = unsafe { libc::kill(target, libc::SIGKILL) };
    if rc == 0 {
        return Ok(());
    }
    let err = io::Error::last_os_error();
    if err.raw_os_error() == Some(libc::ESRCH) {
        Ok(())
    } else {
        Err(err)
    }
}

#[allow(unsafe_code)]
pub fn signal_pid(pid: u32, sig: i32) -> io::Result<()> {
    if pid == 0 || pid > libc::pid_t::MAX as u32 {
        return Err(io::Error::from_raw_os_error(libc::EINVAL));
    }
    // SAFETY: `kill(pid, sig)` with a positive pid targets only that process.
    let rc = unsafe { libc::kill(pid as libc::pid_t, sig) };
    if rc == 0 {
        return Ok(());
    }
    Err(io::Error::last_os_error())
}

/// Return `true` if any process in process group `pgid` still exists.
#[allow(unsafe_code)]
pub fn process_group_alive(pgid: u32) -> bool {
    let Some(target) = pgid_kill_target(pgid) else {
        return false;
    };
    // SAFETY: `kill(-pgid, 0)` with `raw > 1` checks only that process group without delivering a signal.
    let rc = unsafe { libc::kill(target, 0) };
    if rc == 0 {
        return true;
    }
    io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

#[cfg(test)]
#[cfg(target_os = "linux")]
mod tests {
    use super::*;

    #[test]
    fn parse_cpu_list_handles_singles_ranges_and_rejects_bad_input() {
        assert_eq!(parse_cpu_list("0-2,5,7-8").unwrap(), vec![0, 1, 2, 5, 7, 8]);
        assert_eq!(parse_cpu_list("3,1,3").unwrap(), vec![1, 3]);
        assert!(parse_cpu_list("").is_err());
        assert!(parse_cpu_list("4-2").is_err());
        assert!(parse_cpu_list("0,,2").is_err());
    }

    #[test]
    fn effective_cpus_and_child_affinity_match_kernel_status() {
        let avail = effective_cpus().expect("effective_cpus");
        assert!(!avail.is_empty());
        let chosen = vec![avail[0]];
        let mut cmd = Command::new("sh");
        cmd.args([
            "-c",
            "grep '^Cpus_allowed_list:' /proc/self/status",
        ]);
        configure_child_isolation(&mut cmd, &chosen, None).expect("configure");
        let out = cmd.output().expect("spawn");
        assert!(out.status.success());
        let stdout = String::from_utf8_lossy(&out.stdout);
        let list = stdout
            .trim()
            .strip_prefix("Cpus_allowed_list:")
            .expect("Cpus_allowed_list")
            .trim();
        assert_eq!(parse_cpu_list(list).expect("parse"), chosen);
    }

    #[test]
    fn a_plain_directory_is_not_a_cgroup() {
        let dir = std::env::temp_dir().join(format!("isolation-plain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("cgroup.controllers"), "cpu cpuset\n").expect("write");
        assert!(!is_cgroup2_dir(&dir).expect("mountinfo"));
        let _ = std::fs::remove_dir_all(&dir);
        if Path::new("/sys/fs/cgroup/cgroup.controllers").is_file() {
            assert!(is_cgroup2_dir(Path::new("/sys/fs/cgroup")).expect("mountinfo"));
        }
    }

    #[test]
    fn process_group_helpers_reject_overflow_and_protected_pgids() {
        for bad in [1, 0x8000_0000, u32::MAX] {
            let err = kill_process_group(bad).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "pgid {bad}");
            assert!(!process_group_alive(bad), "pgid {bad}");
        }
    }

    #[test]
    fn parse_cpu_list_rejects_unbounded_ranges() {
        assert!(parse_cpu_list("70000").is_err());
        assert!(parse_cpu_list("0-100000").is_err());
        assert!(parse_cpu_list("0-4294967295").is_err());
    }

    /// The Linux arm's own behaviour, unchanged by the Mac split: a child configured with no cgroup and
    /// no CPUs still leads a process group of its own (`setpgid(0, 0)` in the pre-exec hook), so the
    /// group helpers answer for it while it lives and are done with it once it is reaped.
    #[test]
    fn a_child_configured_with_no_cpus_and_no_cgroup_leads_its_own_process_group() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "kill -0 $$"]);
        configure_child_isolation(&mut cmd, &[], None).expect("configure");
        let child = cmd.spawn().expect("spawn");
        let pgid = child.id();
        assert!(process_group_alive(pgid), "the child leads a group while it runs");
        let out = child.wait_with_output().expect("wait");
        assert!(out.status.success());
        assert_eq!(out.stderr.len(), 0, "`kill -0 $$` on its own group leader answered nothing");
        assert!(!process_group_alive(pgid), "the group is gone once its leader is reaped");
        assert!(kill_process_group(pgid).is_ok(), "a reaped leader's group takes no signal");
    }
}

/// The Mac half's answers, compiled only where a Mac has none of the Linux kernel this file reads: an
/// empty CPU list and no cgroup still configure (the local job runs), a cgroup or a pinning is refused
/// with the crate's `Unsupported` answer, and a process group the helpers cannot name is refused too.
#[cfg(test)]
#[cfg(not(target_os = "linux"))]
mod mac_tests {
    use super::*;

    #[test]
    fn a_job_configures_and_runs_when_the_host_has_no_cgroups_and_no_affinity() {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "echo alive"]);
        configure_child_isolation(&mut cmd, &[], None).expect("a local job still configures off Linux");
        let out = cmd.output().expect("spawn");
        assert!(out.status.success());
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "alive");
    }

    #[test]
    fn a_cgroup_or_a_cpu_pin_is_unsupported_never_a_silent_no_op() {
        let dir = std::env::temp_dir().join(format!("isolation-mac-cg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let procs = std::fs::File::create(dir.join("cgroup.procs")).expect("create");
        let mut cmd = Command::new("sh");
        let err = configure_child_isolation(&mut cmd, &[], Some(procs)).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
        let mut cmd = Command::new("sh");
        let err = configure_child_isolation(&mut cmd, &[0], None).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Unsupported, "{err}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_readings_and_the_group_helpers_answer_unsupported_or_refuse() {
        assert_eq!(is_cgroup2_dir(Path::new("/tmp")).unwrap_err().kind(), io::ErrorKind::Unsupported);
        assert_eq!(effective_cpus().unwrap_err().kind(), io::ErrorKind::Unsupported);
        assert!(kill_process_group(0).is_ok(), "pgid 0 is an unset group and takes no signal");
        assert!(!process_group_alive(0), "pgid 0");
        for bad in [1, 0x8000_0000, u32::MAX] {
            assert_eq!(
                kill_process_group(bad).unwrap_err().kind(),
                io::ErrorKind::InvalidInput,
                "pgid {bad}"
            );
            assert!(!process_group_alive(bad), "pgid {bad}");
        }
        assert_eq!(signal_pid(0, libc::SIGKILL).unwrap_err().kind(), io::ErrorKind::InvalidInput);
    }
}
