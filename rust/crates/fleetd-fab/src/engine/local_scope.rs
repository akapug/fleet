//! A user scope survives fabd's unit, but the next fabd cannot waitpid its leader.
//! Run a tiny copy of this binary in the scope to keep the exit beside the existing
//! verified group record. No command or environment is written there.
use super::*;
use fleetd_infra::{fs as files, proc};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::UnixStream;
use std::sync::OnceLock;

const SLICE: &str = "fablocal.slice";
const MONITOR: &str = "--local-scope-monitor";
static LAUNCHER: OnceLock<PathBuf> = OnceLock::new();

// end_left_children walks the whole descendant tree, not just this service's
// cgroup. Exempt only the registered monitors still parented by this fabd.
static MONITORS: Mutex<BTreeMap<u32, u64>> = Mutex::new(BTreeMap::new());
pub(super) struct Keep(u32);
impl Drop for Keep {
    fn drop(&mut self) { MONITORS.lock().unwrap_or_else(|e| e.into_inner()).remove(&self.0); }
}

pub(crate) fn kept_children() -> Vec<u32> {
    MONITORS.lock().unwrap_or_else(|e| e.into_inner()).iter().filter_map(|(&pid, &born)|
        proc::process_state_and_starttime(pid).is_ok_and(|(_, t)| t == born).then_some(pid)).collect()
}

// Only the daemon binary can re-exec itself. Embedded users of the engine retain
// direct children, as do hosts without a user manager or with a delegated root.
pub(crate) fn daemon_entry(args: &[String]) -> Option<i32> {
    if args.first().is_some_and(|a| a == MONITOR) {
        return Some(monitor().unwrap_or_else(|e| { eprintln!("fabd: local scope: {e}"); 125 }));
    }
    #[cfg(target_os = "linux")]
    if let Ok(path) = fleetd_infra::child::systemd_run_for_slice(SLICE) { let _ = LAUNCHER.set(path); }
    None
}

#[derive(Serialize, Deserialize)]
struct Payload {
    argv: Vec<String>,
    env: Vec<(Vec<u8>, Vec<u8>)>,
    group: PathBuf,
    cwd: Option<PathBuf>,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Scope {
    pub(super) pid: u32,
    born: u64,
    boot: String,
    pub(super) cpus: Vec<u32>,
    pub(super) start: SystemTime,
    pub(super) artifact_error: i32,
}

fn publish(path: &Path, data: &[u8]) -> Result<(), FabError> {
    files::replace_atomic(path, data, files::ReplaceOptions { mode: 0o600 })
        .map_err(|e| FabError::internal(format!("saving {}: {e:?}", path.display())))
}

fn monitor() -> Result<i32, Box<dyn std::error::Error>> {
    // The parent sends nothing until the group is durable. A torn send cannot
    // launch. systemd-run sees neither payload variables nor expandable argv.
    let payload: Payload = serde_json::from_reader(std::io::stdin().lock())?;
    let scope = Scope::read(&payload.group)?.ok_or("missing local scope record")?;
    if scope.pid != std::process::id() || !scope.alive()? { return Err("local scope identity changed".into()); }
    let mut cmd = Command::new(payload.argv.first().ok_or("missing command")?);
    cmd.args(&payload.argv[1..]).env_clear().stdin(Stdio::null());
    for (k, v) in payload.env { cmd.env(std::ffi::OsString::from_vec(k), std::ffi::OsString::from_vec(v)); }
    if let Some(dir) = payload.cwd { cmd.current_dir(dir); }
    let mut code = match cmd.status() {
        Ok(status) => status.code().unwrap_or(-1),
        Err(e) => { eprintln!("fabd: local command: {e}"); 125 }
    };
    // A program of it that the kernel ended is no pass, whatever the rest made of it.
    if let Some(words) = crate::probe::detect_self_cgroup_path(&crate::probe::SensorPaths::default()).and_then(|g| crate::this_computer::ran_out(&g)) {
        eprintln!("\n{words}");
        if code == 0 { code = 137; }
    }
    let cpu = process_cpu_s(scope.pid);
    publish(&payload.group.with_file_name("scope-exit"), &serde_json::to_vec(&(code, cpu))?)?;
    Ok(if code < 0 { 125 } else { code })
}

pub(super) struct Launch {
    write: UnixStream,
    bytes: Vec<u8>,
}

impl Launch {
    pub(super) fn wrap(cmd: &mut Command, req: &ExecutionRequest, group: &Path, tasks: u64, weight: u32, grace: Duration) -> Result<Option<Self>, FabError> {
        let Some(binary) = LAUNCHER.get() else { return Ok(None) };
        let payload = Payload {
            argv: req.command.clone(), group: group.to_owned(), cwd: cmd.get_current_dir().map(Path::to_owned),
            env: cmd.get_envs().filter_map(|(k, v)| Some((k.as_bytes().to_vec(), v?.as_bytes().to_vec()))).collect(),
        };
        let (write, read) = UnixStream::pair()?;
        write.set_write_timeout(Some(grace.max(Duration::from_secs(1))))?;
        let mut run = Command::new(binary);
        run.env_clear();
        for key in ["PATH", "HOME", "XDG_RUNTIME_DIR", "DBUS_SESSION_BUS_ADDRESS"] {
            if let Some(value) = std::env::var_os(key) { run.env(key, value); }
        }
        run.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(format!("--slice={SLICE}")).arg(format!("--unit=fab-local-{}.scope", req.attempt_id))
            .arg("--property=KillMode=control-group").arg(format!("--property=TimeoutStopSec={}", grace.as_secs()))
            .arg(format!("--property=CPUWeight={weight}"))
            .arg(format!("--property=TasksMax={}", if tasks == 0 { "infinity".to_owned() } else { tasks.saturating_add(1).to_string() }));
        // Moving out must not silently remove the old unit's hard ceiling. Give
        // each attempt its own copy, tightened by any smaller placement limit.
        let dir = crate::probe::detect_self_cgroup_path(&crate::probe::SensorPaths::default());
        let limit = |name: &str| -> Result<Option<u64>, FabError> {
            let Some(dir) = &dir else { return Ok(None) };
            let raw = match files::read_regular(&dir.join(name)) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                other => other?,
            };
            let raw = String::from_utf8_lossy(&raw);
            if raw.trim() == "max" { return Ok(None); }
            raw.trim().parse().map(Some).map_err(|_| FabError::internal(format!("invalid {name}")))
        };
        let mut max = limit("memory.max")?;
        for prop in &req.memory_props {
            if let Some(n) = prop.strip_prefix("MemoryMax=").and_then(|s| s.parse::<u64>().ok()) {
                max = Some(max.map_or(n, |cap| cap.min(n)));
            } else if prop.starts_with("MemoryHigh=") || prop.starts_with("CPUQuota=") {
                run.arg(format!("--property={prop}"));
            }
        }
        if let Some(n) = max { run.arg(format!("--property=MemoryMax={n}")); }
        if let Some(n) = limit("memory.swap.max")? { run.arg(format!("--property=MemorySwapMax={n}")); }
        run.arg("--").arg(std::env::current_exe()?).arg(MONITOR).stdin(Stdio::from(std::os::fd::OwnedFd::from(read)));
        proc::open_control_signals(&mut run);
        *cmd = run;
        Ok(Some(Self { write, bytes: serde_json::to_vec(&payload)? }))
    }

    pub(super) fn register(&self, group: &Path, pid: u32, cores: &[u32], start: SystemTime, artifact_error: i32) -> Result<Keep, FabError> {
        let (_, born) = proc::process_state_and_starttime(pid).map_err(|e| FabError::internal(format!("local scope leader: {e:?}")))?;
        let boot = proc::host_boot_id().ok_or_else(|| FabError::internal("local boot id unavailable"))?;
        let record = Scope { pid, born, boot, cpus: cores.to_vec(), start, artifact_error };
        // Keep the first two fields readable by the existing restart-stop path.
        publish(group, format!("{pid} {born}\nscope {}", serde_json::to_string(&record)?).as_bytes())?;
        MONITORS.lock().unwrap_or_else(|e| e.into_inner()).insert(pid, born);
        Ok(Keep(pid))
    }

    pub(super) fn release(mut self) -> std::io::Result<()> { self.write.write_all(&self.bytes) }
}

fn scope_dir(unit: &str) -> Option<PathBuf> {
    let dir = crate::probe::detect_self_cgroup_path(&crate::probe::SensorPaths::default())?;
    let manager = dir.ancestors().find(|d| d.file_name().is_some_and(|n| n.as_bytes().starts_with(b"user@")))?;
    Some(manager.join(SLICE).join(unit))
}

pub(super) fn cpu_dir(key: &str) -> Option<PathBuf> {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') { return None; }
    scope_dir(&format!("fab-local-{key}.scope"))
}

// A process group can lose its leader, and a descendant can leave that group.
// A stop request proves neither empty. Check the kernel, including descendants;
// if the manager root isn't visible ask the manager for positive proof of absence.
#[cfg(target_os = "linux")]
fn empty(unit: &str, grace: Duration) -> bool {
    if let Some(path) = scope_dir(unit) {
        return match files::read_regular(&path.join("cgroup.events")) {
            Ok(raw) => raw.split(|b| *b == b'\n').any(|line| line == b"populated 0"),
            Err(e) => e.kind() == std::io::ErrorKind::NotFound && matches!(path.try_exists(), Ok(false)),
        };
    }
    let mut cmd = Command::new("systemctl");
    cmd.args(["--user", "show", "-p", "LoadState", "-p", "ActiveState", unit]);
    fleetd_infra::child::capped(&mut cmd, None, grace, 1024).is_ok_and(|out| {
        let text = out.out_text();
        out.finished() && text.lines().any(|l| l == "LoadState=not-found") && text.lines().any(|l| l == "ActiveState=inactive")
    })
}

impl LocalProcessExecutor {
    pub(super) fn drain_scope(&self, key: &str, pgid: u32) -> Result<(), FabError> {
        #[cfg(target_os = "linux")]
        if key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-') {
            let unit = format!("fab-local-{key}.scope");
            if !empty(&unit, self.kill_grace) || fleetd_infra::isolation::process_group_alive(pgid) {
                fleetd_infra::child::stop_transient_unit(&unit, self.kill_grace);
                if !self.group_gone(pgid, self.stop_drain) || !empty(&unit, self.kill_grace) {
                    return Err(FabError::new(ErrorCode::ExecutorUnreachable, format!("cannot confirm {unit} and group {pgid} empty")));
                }
            }
            return Ok(());
        }
        Err(FabError::new(ErrorCode::ExecutorUnreachable, format!("cannot verify local scope {key} group {pgid}")))
    }
}

pub(super) fn forget(root: &Path, key: &str) {
    let Ok(group) = local_group_file(root, key) else { return };
    if !matches!(Scope::read(&group), Ok(Some(_))) { return; }
    let _ = fs::remove_file(group.with_file_name("scope-exit"));
    let _ = fs::remove_file(&group);
    if let Some(dir) = group.parent() { let _ = fs::remove_dir(dir); }
}

impl Scope {
    pub(super) fn read(group: &Path) -> Result<Option<Self>, FabError> {
        let bytes = match files::read_regular(group) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            other => other?,
        };
        let Some(data) = bytes.splitn(2, |c| *c == b'\n').nth(1) else { return Ok(None) };
        data.strip_prefix(b"scope ").map(serde_json::from_slice).transpose().map_err(Into::into)
    }

    pub(super) fn alive(&self) -> Result<bool, FabError> {
        let boot = proc::host_boot_id().ok_or_else(|| FabError::new(ErrorCode::Unavailable, "local boot id unreadable"))?;
        if boot != self.boot { return Ok(false); }
        match proc::process_state_and_starttime(self.pid) {
            Ok((state, born)) => Ok(born == self.born && !matches!(state.as_str(), "Z" | "X")),
            Err(std::io::ErrorKind::NotFound) => Ok(false),
            Err(e) => Err(FabError::new(ErrorCode::Unavailable, format!("local scope leader {}: {e:?}", self.pid))),
        }
    }

    pub(super) fn kill(&self) -> Result<(), FabError> {
        if self.alive()? { proc::signal_verified(self.pid, self.born, proc::SIGKILL)?; }
        Ok(())
    }

    pub(super) fn exit(group: &Path) -> Result<Option<(i32, Option<f64>)>, FabError> {
        match files::read_regular(&group.with_file_name("scope-exit")) {
            Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    pub(super) fn probe(&self, group: &Path) -> Result<PersistedAttempt, FabError> {
        if self.alive()? { return Ok(PersistedAttempt::Alive); }
        Ok(match Self::exit(group)? {
            Some((code, _)) => PersistedAttempt::Exited(code),
            None => PersistedAttempt::Ended,
        })
    }
}
