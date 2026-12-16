//! Docker objects a job left behind, reaped by node GC (class docker; gen3 `fabd/dockergc.py`
//! at `b511d98c4f4d96f2382f79b7eff98693c078fcb7`).
//!
//! Consolidated engine covering labeled containers/networks/volumes (`sweep`), `fab.keep-until`,
//! holder/in-use checks, `Loops`, `BindDirs` (`ROOT_RMTREE`), and unlabeled retention (`retain`).

use fleetd_infra::fs::configwrite::expand_path;
use fleetd_infra::fs::{open_no_follow, read_no_follow};
use fleetd_infra::peer::effective_uid;
use fleetd_infra::regex::{python as compile_python_regex, Regex};
use fleetd_infra::time::UtcTimestamp;
use serde_json::{Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::Duration;

pub const CALL_S: u64 = 60;
pub const LABEL: &str = "fab.job";
pub const ROOT_LABEL: &str = "fab.root";
pub const KEEP_LABEL: &str = "fab.keep-until";
pub const BIND_LABEL: &str = "fab.bind-path";
pub const DELETED: &str = " (deleted)";
pub const LOSETUP_COLUMNS: &str = "NAME,BACK-FILE,BACK-INO,BACK-MAJ:MIN";
pub const ROOT_RMTREE_S: u64 = 600;
pub const UNKNOWN_BEFORE: i64 = 86_400;

pub struct KindSpec {
    pub kind: &'static str,
    pub list_argv: &'static [&'static str],
    pub inspect_argv: &'static [&'static str],
    pub remove_argv: &'static [&'static str],
    pub created_field: &'static str,
}

pub const KINDS: &[KindSpec] = &[
    KindSpec { kind: "container", list_argv: &["ps", "-aq", "--no-trunc"], inspect_argv: &["container", "inspect", "--size"], remove_argv: &["rm", "-f", "-v"], created_field: "Created" },
    KindSpec { kind: "network", list_argv: &["network", "ls", "-q", "--no-trunc"], inspect_argv: &["network", "inspect"], remove_argv: &["network", "rm"], created_field: "Created" },
    KindSpec { kind: "volume", list_argv: &["volume", "ls", "-q"], inspect_argv: &["volume", "inspect"], remove_argv: &["volume", "rm"], created_field: "CreatedAt" },
];

pub const IN_USE: &[&str] = &["volume is in use", "has active endpoints"];
const RETENTION_KEYS: &[&str] = &[
    "images", "image_min_age_h", "keep_per_repo", "pins",
    "builder_max_age_h", "builder_keep_gb", "stale_days", "stale_re",
];
pub const UNIT_DIRS: &[&str] = &["~/.config/systemd/user", "/etc/systemd/system"];

const MAX_SYSFS_BYTES: u64 = 64 * 1024;
const MAX_MOUNTINFO_BYTES: u64 = 16 * 1024 * 1024;
const MAX_RECORD_BYTES: u64 = 1024 * 1024;
const MAX_UNIT_BYTES: u64 = 4 * 1024 * 1024;
const MAX_CMD_OUTPUT_BYTES: usize = 16 * 1024 * 1024;

/// Root half of bind-dir removal (`sudo -n python3 -I -c ROOT_RMTREE DIR ST_DEV ST_INO`),
/// matching gen3 `fabd/dockergc.py` verbatim. Path and inode pair ride strictly as argv.
pub const ROOT_RMTREE: &str = r#"
import errno, os, stat, sys
path, dev, ino = sys.argv[1], int(sys.argv[2]), int(sys.argv[3])
parts = [p for p in path.split("/") if p]
if not path.startswith("/") or path.startswith("//") or not parts or any(p in (".", "..") for p in parts):
    sys.exit("%s is not an absolute, normal path" % path)
flags = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW
pfd = os.open("/", os.O_RDONLY | os.O_DIRECTORY)
dfd = None
try:
    for i, part in enumerate(parts):
        try:
            nfd = os.open(part, flags, dir_fd=pfd)
        except OSError as exc:
            here = "/" + "/".join(parts[:i + 1])
            if exc.errno in (errno.ELOOP, errno.ENOTDIR):
                try:
                    lst = os.lstat(part, dir_fd=pfd)
                except OSError:
                    lst = None
                if exc.errno == errno.ELOOP or (lst is not None and stat.S_ISLNK(lst.st_mode)):
                    sys.exit("%s is a symlink, never followed" % here)
                sys.exit("%s is not a directory" % here)
            sys.exit("bind dir unread as root (%s)" % exc)
        if i < len(parts) - 1:
            os.close(pfd)
            pfd = nfd
        else:
            dfd = nfd
    st = os.fstat(dfd)
    if not stat.S_ISDIR(st.st_mode):
        sys.exit("%s is not a directory" % path)
    if (st.st_dev, st.st_ino) != (dev, ino):
        sys.exit("%s was replaced during the pass" % path)
    def mnt(fd):
        try:
            with open("/proc/self/fdinfo/%d" % fd, encoding="ascii") as info:
                for line in info:
                    if line.startswith("mnt_id:"):
                        return int(line.split()[1])
        except (OSError, ValueError) as exc:
            sys.exit("removal stopped: mount id unread (%s)" % exc)
        sys.exit("removal stopped: mount id unread (no mnt_id in fdinfo)")
    top_mnt = mnt(dfd)
    if mnt(pfd) != top_mnt:
        sys.exit("%s is a mountpoint" % path)
    def purge(fd):
        for name in os.listdir(fd):
            est = os.lstat(name, dir_fd=fd)
            if stat.S_ISDIR(est.st_mode):
                try:
                    sub = os.open(name, flags, dir_fd=fd)
                except OSError as exc:
                    if exc.errno in (errno.ELOOP, errno.ENOTDIR):
                        os.unlink(name, dir_fd=fd)
                        continue
                    raise
                try:
                    if os.fstat(sub).st_dev != dev:
                        sys.exit("removal stopped: %s is on another filesystem" % name)
                    if mnt(sub) != top_mnt:
                        sys.exit("removal stopped: %s is on another mount" % name)
                    purge(sub)
                finally:
                    os.close(sub)
                os.rmdir(name, dir_fd=fd)
            else:
                os.unlink(name, dir_fd=fd)
    try:
        purge(dfd)
        os.close(dfd)
        dfd = None
        os.rmdir(parts[-1], dir_fd=pfd)
    except OSError as exc:
        sys.exit("removal stopped: %s" % exc)
    except RecursionError:
        sys.exit("removal stopped: the tree is nested deeper than this walk goes")
finally:
    if dfd is not None:
        os.close(dfd)
    os.close(pfd)
"#;

// ---------------------------------------------------------------------------
// Command runner and runtime environment seams
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandOutput { pub returncode: i32, pub stdout: String, pub stderr: String }

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandError { TimedOut(Duration), Io(String) }

impl std::fmt::Display for CommandError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut(d) => write!(f, "command timed out after {}s", d.as_secs()),
            Self::Io(msg) => f.write_str(msg),
        }
    }
}

pub trait CommandRunner {
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> Result<CommandOutput, CommandError>;
}

#[derive(Debug, Default, Clone)]
pub struct SystemCommandRunner { pub env_overrides: BTreeMap<String, String> }

impl CommandRunner for SystemCommandRunner {
    fn run(&self, program: &str, args: &[String], timeout: Duration) -> Result<CommandOutput, CommandError> {
        let mut cmd = Command::new(program);
        cmd.args(args);
        for (k, v) in &self.env_overrides { cmd.env(k, v); }
        let got = fleetd_infra::child::capped(&mut cmd, None, timeout, MAX_CMD_OUTPUT_BYTES)
            .map_err(|e| CommandError::Io(e.to_string()))?;
        let Some(st) = got.status else {
            return Err(CommandError::TimedOut(timeout));
        };
        let returncode = st.code().unwrap_or_else(|| st.signal().map_or(1, |s| -s));
        Ok(CommandOutput { returncode, stdout: got.out_text(), stderr: got.err_text() })
    }
}

#[derive(Debug, Clone)]
pub struct GcRuntime {
    pub euid: Option<u32>, pub now_override: Option<i64>, pub sysfs: PathBuf, pub mountinfo: PathBuf,
    pub path_env: Option<String>, pub home: Option<String>, pub login_home: Option<String>,
    pub docker_host: Option<String>, pub docker_sock: PathBuf, pub python_bin: String, pub unit_dirs: Option<Vec<String>>,
}

impl Default for GcRuntime {
    fn default() -> Self {
        let env_path = |k: &str, def: &str| std::env::var(k).ok().filter(|v| !v.is_empty()).map_or_else(|| PathBuf::from(def), PathBuf::from);
        Self {
            euid: None, now_override: None,
            sysfs: env_path("FAB_GC_SYSFS", "/sys"), mountinfo: env_path("FAB_GC_MOUNTINFO", "/proc/self/mountinfo"),
            path_env: std::env::var("PATH").ok(), home: std::env::var("HOME").ok(),
            login_home: std::env::var("FABD_LOGIN_HOME").ok(),
            docker_host: std::env::var("DOCKER_HOST").ok().filter(|v| !v.is_empty()),
            docker_sock: PathBuf::from("/var/run/docker.sock"), python_bin: "python3".into(), unit_dirs: None,
        }
    }
}

impl GcRuntime {
    pub fn effective_uid(&self) -> u32 { self.euid.unwrap_or_else(effective_uid) }
    pub fn now(&self) -> i64 { self.now_override.unwrap_or_else(|| UtcTimestamp::now().map_or(0, |t| t.unix_parts().0)) }
    pub fn which(&self, cmd: &str, extra_path: Option<&str>) -> Option<PathBuf> {
        if cmd.contains('/') { let p = Path::new(cmd); return is_executable_file(p).then(|| p.to_path_buf()); }
        let base = self.path_env.as_deref().unwrap_or("");
        let search = match extra_path {
            Some(ex) if base.is_empty() => ex.to_string(),
            Some(ex) => format!("{base}:{ex}"),
            None => base.to_string(),
        };
        search.split(':').filter(|d| !d.is_empty()).map(|d| Path::new(d).join(cmd)).find(|p| is_executable_file(p))
    }
}

fn is_executable_file(path: &Path) -> bool { fs::metadata(path).is_ok_and(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0) }
pub fn root_sudo(runtime: &GcRuntime) -> Option<PathBuf> { (runtime.effective_uid() != 0).then(|| runtime.which("sudo", None)).flatten() }

// ---------------------------------------------------------------------------
// Time, keep-until, run records, and Docker CLI wrappers
// ---------------------------------------------------------------------------

pub fn created_at(text: &str) -> Option<i64> {
    let b = text.as_bytes();
    if !text.is_ascii() || b.len() < 20 || b[4] != b'-' || b[7] != b'-' || b[10] != b'T' || b[13] != b':' || b[16] != b':' { return None; }
    let mut pos = 19;
    if pos < b.len() && b[pos] == b'.' {
        pos += 1;
        let start = pos;
        while pos < b.len() && b[pos].is_ascii_digit() { pos += 1; }
        if pos == start { return None; }
    }
    let zone = &text[pos..];
    match zone.as_bytes() {
        [b'Z'] => {}
        [b'+' | b'-', h1, h2, b':', m1, m2] if [h1, h2, m1, m2].iter().all(|c| c.is_ascii_digit()) => {}
        _ => return None,
    }
    UtcTimestamp::parse_rfc3339(&format!("{}{zone}", &text[..19])).map(|ts| ts.unix_parts().0)
}

fn created_at_val(val: Option<&Value>) -> Option<i64> { val.and_then(Value::as_str).and_then(created_at) }
pub fn known_time(text: &str) -> Option<i64> { created_at(text).filter(|&w| w > UNKNOWN_BEFORE) }

pub fn iso(when: i64) -> String { fleetd_infra::time::epoch_ts(when) }

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeepUntil { At(i64), Unbounded }
impl KeepUntil {
    pub fn holds(self, now: i64) -> bool { match self { Self::At(u) => now < u, Self::Unbounded => true } }
}

pub fn kept(labels: &BTreeMap<String, String>, born: Option<i64>, limits: Option<(i64, i64)>) -> (Option<KeepUntil>, Option<String>) {
    let Some(value) = labels.get(KEEP_LABEL) else { return (None, None); };
    let Some((keep_max, keep_default)) = limits else {
        let shown = if value.is_empty() { "with no time" } else { value.as_str() };
        return (Some(KeepUntil::Unbounded), Some(format!("fab.keep-until {shown}, keep limits unread")));
    };
    let (what, asked) = if value.is_empty() {
        ("fab.keep-until with no time".into(), born.map(|b| b.saturating_add(keep_default)))
    } else {
        let what = format!("fab.keep-until {}", truncate_chars(value, 40));
        match created_at(value) {
            Some(ts) => (what, Some(ts)),
            None => return (None, Some(format!("{what} does not read as an RFC 3339 instant, no keep"))),
        }
    };
    let (Some(born_ts), Some(asked_ts)) = (born, asked) else {
        return (None, Some(format!("{what}, creation time unread, no keep")));
    };
    let until = asked_ts.min(born_ts.saturating_add(keep_max));
    let note = if until < asked_ts {
        format!("{what} clamped to {} (created + max {keep_max}s)", iso(until))
    } else if !value.is_empty() {
        what
    } else {
        format!("{what}: {} (created + {keep_default}s)", iso(until))
    };
    (Some(KeepUntil::At(until)), Some(note))
}

fn valid_record_segment(s: &str) -> bool {
    !s.is_empty() && s != "." && s != ".." && !s.contains(['/', '\\', '\0'])
}

pub fn open_record(logs: &Path, key: &str, end: &str) -> io::Result<Option<File>> {
    if !valid_record_segment(key) || end.contains(['/', '\\', '\0']) {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid record key or suffix"));
    }
    let mut opts = OpenOptions::new();
    opts.read(true);
    match open_no_follow(&logs.join(format!("{key}{end}")), &mut opts, true) {
        Ok(file) => Ok(Some(file)),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            if end != ".spec" && path_lexists(&logs.join(format!("{key}.spec"))) { Err(err) } else { Ok(None) }
        }
        Err(err) => Err(err),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum JobState { Live, Terminal(i64), Unknown }

fn is_valid_job_id(job: &str) -> bool {
    job.strip_prefix("job_").is_some_and(|h| (1..=64).contains(&h.len()) && h.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)))
}

fn list_job_specs(logs: &Path, suffix: &str) -> io::Result<Vec<PathBuf>> {
    let needle = format!("-{suffix}.spec");
    let rd = match fs::read_dir(logs) {
        Ok(rd) => rd,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e),
    };
    let mut out = Vec::new();
    for entry in rd {
        let entry = entry?;
        let name = entry.file_name();
        let s = name.to_string_lossy();
        if !s.starts_with('.') && s.ends_with(&needle) { out.push(entry.path()); }
    }
    out.sort();
    Ok(out)
}

pub fn job_state(job: &str, logs: &Path, hot: &Path) -> Result<JobState, String> {
    job_state_with_hooks(job, logs, hot, list_job_specs, open_record)
}

pub fn job_state_with_hooks<L, O>(job: &str, logs: &Path, hot: &Path, list_specs: L, mut open_rec: O) -> Result<JobState, String>
where L: FnOnce(&Path, &str) -> io::Result<Vec<PathBuf>>, O: FnMut(&Path, &str, &str) -> io::Result<Option<File>> {
    if !is_valid_job_id(job) { return Ok(JobState::Unknown); }
    let paths = list_specs(logs, &job[4..]).map_err(|e| format!("logs unreadable ({e})"))?;
    let (mut ended, mut found): (Option<i64>, bool) = (None, false);
    for path in paths {
        let Some(key) = path.file_name().and_then(|s| s.to_str()).and_then(|s| s.strip_suffix(".spec")) else { continue };
        let Some(mut file) = open_rec(logs, key, ".spec").map_err(|e| format!("spec {key} unreadable ({e})"))? else { continue };
        if !file.metadata().map_err(|e| format!("spec {key} unreadable ({e})"))?.file_type().is_file() {
            return Err(format!("spec {key} unreadable (not a regular file)"));
        }
        let mut buf = Vec::new();
        file.by_ref().take(MAX_RECORD_BYTES.saturating_add(1)).read_to_end(&mut buf).map_err(|e| format!("spec {key} unreadable ({e})"))?;
        if buf.len() as u64 > MAX_RECORD_BYTES { return Err(format!("spec {key} unreadable (record over bound)")); }
        let doc: Value = serde_json::from_slice(&buf).map_err(|e| format!("spec {key} unreadable ({e})"))?;
        let obj = doc.as_object().ok_or_else(|| format!("spec {key} unreadable (not a JSON object)"))?;
        if obj.get("job_id").and_then(Value::as_str) != Some(job) { continue; }
        if path_lexists(&hot.join("jobs").join(key).join("socket-retained")) { return Ok(JobState::Live); }
        let exit_file = match open_rec(logs, key, ".exit") {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(JobState::Live),
            Err(e) => return Err(format!("exit {key} unreadable ({e})")),
            Ok(None) => continue,
            Ok(Some(f)) => f,
        };
        let info = exit_file.metadata().map_err(|e| format!("exit {key} unreadable ({e})"))?;
        if !info.file_type().is_file() { return Ok(JobState::Live); }
        found = true;
        ended = Some(ended.map_or(info.mtime(), |p| p.max(info.mtime())));
    }
    Ok(if found { JobState::Terminal(ended.unwrap_or(0)) } else { JobState::Unknown })
}

pub fn docker(runner: &dyn CommandRunner, docker_bin: &str, words: &[String]) -> Result<CommandOutput, CommandError> {
    runner.run(docker_bin, words, Duration::from_secs(CALL_S))
}

pub fn first_line(done: &CommandOutput) -> String {
    done.stderr.trim().lines().next().or_else(|| done.stdout.trim().lines().next())
        .map_or_else(|| format!("rc {}", done.returncode), |l| truncate_chars(l, 200))
}

fn stderr_first(done: &CommandOutput) -> String {
    done.stderr.trim().lines().next().map_or_else(|| format!("rc {}", done.returncode), str::to_string)
}

pub fn listing(
    runner: &dyn CommandRunner, docker_bin: &str, _kind: &str,
    list_argv: &[&str], inspect_argv: &[&str], labeled: bool,
) -> Result<Vec<Map<String, Value>>, String> {
    let mut args: Vec<String> = list_argv.iter().map(|s| (*s).to_string()).collect();
    if labeled { args.extend(["--filter".into(), format!("label={LABEL}")]); }
    let listed = docker(runner, docker_bin, &args).map_err(|e| e.to_string())?;
    if listed.returncode != 0 { return Err(stderr_first(&listed)); }
    let (mut seen, mut ids) = (HashSet::new(), Vec::new());
    for id in listed.stdout.split_whitespace() { if seen.insert(id) { ids.push(id.to_string()); } }
    if ids.is_empty() { return Ok(Vec::new()); }
    let mut show_args: Vec<String> = inspect_argv.iter().map(|s| (*s).to_string()).collect();
    show_args.extend(ids);
    let shown = docker(runner, docker_bin, &show_args).map_err(|e| e.to_string())?;
    if shown.returncode != 0 { return Err(format!("inspect: {}", stderr_first(&shown))); }
    let val: Value = serde_json::from_str(&shown.stdout).map_err(|e| e.to_string())?;
    let arr = val.as_array().ok_or_else(|| "inspect did not answer a list of objects".to_string())?;
    arr.iter().map(|v| v.as_object().cloned().ok_or_else(|| "inspect did not answer a list of objects".to_string())).collect()
}

pub fn holders(runner: &dyn CommandRunner, docker_bin: &str, kind: &str, name: &str) -> Result<Vec<(String, String)>, String> {
    let args = vec![
        "ps".into(), "-a".into(), "--filter".into(), format!("{kind}={name}"),
        "--format".into(), format!("{{{{.Names}}}}\t{{{{.Label \"{LABEL}\"}}}}"),
    ];
    let done = docker(runner, docker_bin, &args).map_err(|e| truncate_chars(&e.to_string(), 200))?;
    if done.returncode != 0 { return Err(first_line(&done)); }
    Ok(done.stdout.lines().filter(|l| !l.trim().is_empty()).map(|l| {
        let mut p = l.split('\t');
        (p.next().unwrap_or("").into(), p.next().unwrap_or("").into())
    }).collect())
}

// ---------------------------------------------------------------------------
// Loops: detach loop devices backed by files deleted by removed volumes
// ---------------------------------------------------------------------------

pub type LoopEntries = Vec<(String, String)>;

#[derive(Debug, Clone)]
pub struct LoopSnapshot {
    pub mount: Option<String>, pub links: BTreeMap<String, String>,
    pub dev: Option<String>, pub ids: Option<BTreeMap<String, (String, u64)>>,
}

#[derive(Debug, Clone)]
pub struct Loops {
    pub sysfs: PathBuf, pub mountinfo: PathBuf, pub losetup: Option<PathBuf>, pub sudo: Option<PathBuf>,
    pub refused: Option<String>, pub left: Vec<String>, pub failed: usize,
}

impl Loops {
    pub fn new(runtime: &GcRuntime) -> Self { Self::with_sysfs(runtime, None) }
    pub fn with_sysfs(runtime: &GcRuntime, sysfs: Option<PathBuf>) -> Self {
        Self {
            sysfs: sysfs.unwrap_or_else(|| runtime.sysfs.clone()), mountinfo: runtime.mountinfo.clone(),
            losetup: runtime.which("losetup", Some("/usr/sbin:/sbin")), sudo: root_sudo(runtime),
            refused: None, left: Vec::new(), failed: 0,
        }
    }

    pub fn backing(&self) -> BTreeMap<String, String> {
        let mut found = BTreeMap::new();
        let Ok(rd) = fs::read_dir(self.sysfs.join("block")) else { return found };
        for entry in rd.flatten() {
            let name = entry.file_name();
            let ns = name.to_string_lossy();
            if !ns.starts_with("loop") { continue; }
            if let Ok((bytes, _)) = read_no_follow(&entry.path().join("loop").join("backing_file"), MAX_SYSFS_BYTES, false) {
                found.insert(ns.into_owned(), String::from_utf8_lossy(&bytes).trim_end_matches('\n').to_string());
            }
        }
        found
    }

    pub fn root(&mut self, runner: &dyn CommandRunner, runtime: &GcRuntime, words: &[String]) -> Option<CommandOutput> {
        if self.refused.is_none() && self.losetup.is_none() { self.refused = Some("no losetup on this node".into()); }
        if self.refused.is_none() && self.sudo.is_none() && runtime.effective_uid() != 0 { self.refused = Some("no sudo on this node".into()); }
        if self.refused.is_some() { return None; }
        let losetup = self.losetup.as_ref()?.to_string_lossy().into_owned();
        let (prog, argv) = match &self.sudo {
            None => (losetup, words.to_vec()),
            Some(s) => {
                let mut a = vec!["-n".into(), losetup];
                a.extend(words.iter().cloned());
                (s.to_string_lossy().into_owned(), a)
            }
        };
        let done = runner.run(&prog, &argv, Duration::from_secs(CALL_S)).unwrap_or_else(|e| CommandOutput {
            returncode: 1, stdout: String::new(), stderr: truncate_chars(&e.to_string(), 200),
        });
        if self.sudo.is_some() && done.returncode != 0 {
            let line = first_line(&done);
            if line.starts_with("sudo:") || line.starts_with("Sorry, user") { self.refused = Some(line); return None; }
        }
        Some(done)
    }

    pub fn identities(&mut self, runner: &dyn CommandRunner, runtime: &GcRuntime) -> Option<BTreeMap<String, (String, u64)>> {
        let done = self.root(runner, runtime, &["--json".into(), "--list".into(), "--output".into(), LOSETUP_COLUMNS.into()])?;
        if done.returncode != 0 { return None; }
        let rows = if done.stdout.trim().is_empty() { Vec::new() } else {
            serde_json::from_str::<Value>(&done.stdout).ok()?.as_object()?.get("loopdevices").and_then(Value::as_array).cloned().unwrap_or_default()
        };
        let mut found = BTreeMap::new();
        for row in rows {
            let Some(o) = row.as_object() else { continue };
            let (Some(name), Some(dev)) = (o.get("name").and_then(Value::as_str), o.get("back-maj:min").and_then(Value::as_str).filter(|d| is_maj_min(d))) else { continue };
            let ino = match o.get("back-ino") {
                Some(Value::Number(n)) => n.as_u64(),
                Some(Value::String(s)) if is_ascii_digits(s) => s.parse().ok(),
                _ => None,
            };
            if let Some(ino) = ino {
                let base = Path::new(name).file_name().map_or_else(|| name.to_string(), |s| s.to_string_lossy().into_owned());
                found.insert(base, (dev.to_string(), ino));
            }
        }
        Some(found)
    }

    pub fn device(path: &Path) -> Option<String> {
        let mut cur = Some(path);
        while let Some(p) = cur.filter(|p| !p.as_os_str().is_empty()) {
            if let Ok(st) = fs::metadata(p) { return Some(format!("{}:{}", dev_major(st.dev()), dev_minor(st.dev()))); }
            cur = p.parent().filter(|par| *par != p);
        }
        None
    }

    pub fn before(&mut self, runner: &dyn CommandRunner, runtime: &GcRuntime, row: &Map<String, Value>) -> LoopSnapshot {
        let mount_raw = row.get("Mountpoint").and_then(Value::as_str).filter(|s| s.starts_with('/'));
        let links = self.backing();
        let ids = if links.values().any(|t| !t.ends_with(DELETED)) { self.identities(runner, runtime) } else { Some(BTreeMap::new()) };
        LoopSnapshot {
            mount: mount_raw.map(|m| m.trim_end_matches('/').to_string()),
            links, dev: mount_raw.and_then(|m| Self::device(Path::new(m))), ids,
        }
    }

    pub fn judge(&mut self, runner: &dyn CommandRunner, runtime: &GcRuntime, snap: &LoopSnapshot) -> (LoopEntries, LoopEntries) {
        let (mut mine, mut unsure, mut ids, mut read) = (Vec::new(), Vec::new(), None, false);
        for (name, text) in self.backing() {
            let Some(path) = text.strip_suffix(DELETED) else { continue };
            if snap.mount.as_deref().filter(|s| !s.is_empty()).is_some_and(|m| path.starts_with(&format!("{m}/"))) {
                mine.push((name, text));
                continue;
            }
            if snap.links.get(&name).map(String::as_str) != Some(path) { continue; }
            if !read { ids = snap.ids.as_ref().and_then(|_| self.identities(runner, runtime)); read = true; }
            let (first, now) = (snap.ids.as_ref().and_then(|m| m.get(&name)), ids.as_ref().and_then(|m| m.get(&name)));
            if snap.ids.is_none() || ids.is_none() { unsure.push((name, text)); }
            else if let (Some(f), Some(n)) = (first, now) {
                if f == n && snap.dev.as_deref() == Some(f.0.as_str()) { mine.push((name, text)); }
            }
        }
        (mine, unsure)
    }

    pub fn mounted(&self, name: &str) -> Option<String> {
        let top = self.sysfs.join("block").join(name);
        if let Ok(rd) = fs::read_dir(top.join("holders")) {
            let mut held: Vec<String> = rd.flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
            held.sort();
            if !held.is_empty() { return Some(format!("held by {}", held.join(", "))); }
        }
        let mut dev_paths = vec![top.join("dev")];
        let prefix = format!("{name}p");
        if let Ok(rd) = fs::read_dir(&top) {
            dev_paths.extend(rd.flatten().filter(|e| e.file_name().to_string_lossy().starts_with(&prefix)).map(|e| e.path().join("dev")));
        }
        let devs: HashSet<String> = dev_paths.into_iter().filter_map(|p| read_no_follow(&p, MAX_SYSFS_BYTES, false).ok())
            .map(|(b, _)| String::from_utf8_lossy(&b).trim().to_string()).filter(|s| !s.is_empty()).collect();
        let (bytes, _) = read_no_follow(&self.mountinfo, MAX_MOUNTINFO_BYTES, false).ok()?;
        for line in String::from_utf8_lossy(&bytes).lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() > 4 && devs.contains(f[2]) { return Some(format!("mounted at {}", f[4])); }
        }
        None
    }

    pub fn after<F: FnMut(&str)>(&mut self, runner: &dyn CommandRunner, runtime: &GcRuntime, say: &mut F, volume: &str, snap: &LoopSnapshot) {
        let (mine, unsure) = self.judge(runner, runtime, snap);
        self.release(runner, runtime, say, volume, mine, unsure);
    }

    pub fn release<F: FnMut(&str)>(&mut self, runner: &dyn CommandRunner, runtime: &GcRuntime, say: &mut F, volume: &str, mine: LoopEntries, unsure: LoopEntries) {
        if self.refused.is_some() { self.left.extend(mine.into_iter().chain(unsure).map(|(n, _)| n)); return; }
        for (n, t) in unsure { say(&format!("class docker: left {n} (backing {t}, volume {volume}: backing identity unread)")); }
        for (n, t) in mine {
            if let Some(busy) = self.mounted(&n) { say(&format!("class docker: left {n} (backing {t}, volume {volume}: {busy})")); continue; }
            let Some(done) = self.root(runner, runtime, &["--detach".into(), format!("/dev/{n}")]) else { self.left.push(n); continue; };
            if done.returncode == 0 {
                if self.sysfs.join("block").join(&n).join("loop").join("backing_file").exists() {
                    say(&format!("class docker: left {n} (backing {t}, volume {volume}: still open, the kernel defers its detach to the last close)"));
                } else {
                    say(&format!("class docker: detached {n} (backing {t}, volume {volume})"));
                }
                continue;
            }
            let line = first_line(&done);
            if line.to_lowercase().contains("busy") {
                say(&format!("class docker: left {n} (backing {t}, volume {volume}: in use: {line})"));
            } else {
                say(&format!("class docker: FAILED to detach {n} (backing {t}, volume {volume}: {line})"));
                self.failed += 1;
            }
        }
    }

    pub fn finish<F: FnMut(&str)>(&self, say: &mut F) -> usize {
        if !self.left.is_empty() {
            say(&format!("class docker: left {} loop device(s) on files removed volumes deleted ({}; {})",
                self.left.len(), self.left.join(", "), self.refused.as_deref().unwrap_or("")));
        }
        self.failed
    }
}

// ---------------------------------------------------------------------------
// BindDirs: guarded deletion of bind-backed volume host directories
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Refused(pub String);
impl std::fmt::Display for Refused { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str(&self.0) } }
impl std::error::Error for Refused {}

#[derive(Debug, Clone)]
pub struct BindDirs {
    pub roots: Vec<String>, pub never: Vec<String>, pub docker_bin: Option<String>,
    pub sudo: Option<PathBuf>, reader: Option<Loops>,
}

impl BindDirs {
    pub fn new(roots: Vec<String>, never: Vec<String>, runtime: &GcRuntime, docker_bin: Option<String>) -> Self {
        Self { roots, never, docker_bin, sudo: root_sudo(runtime), reader: None }
    }

    pub fn remove(&self, runner: &dyn CommandRunner, runtime: &GcRuntime, path: &str, top: &fs::Metadata) -> Result<(), Refused> {
        let is_root = runtime.effective_uid() == 0;
        let how = if is_root { "as root" } else { "through sudo -n" };
        let tail = [runtime.python_bin.clone(), "-I".into(), "-c".into(), ROOT_RMTREE.into(), path.into(), top.dev().to_string(), top.ino().to_string()];
        let (prog, argv) = if is_root { (tail[0].clone(), tail[1..].to_vec()) } else {
            let s = self.sudo.as_ref().ok_or_else(|| Refused("not root and no sudo on this node".into()))?;
            let mut a = vec!["-n".into()];
            a.extend(tail);
            (s.to_string_lossy().into_owned(), a)
        };
        let done = match runner.run(&prog, &argv, Duration::from_secs(ROOT_RMTREE_S)) {
            Ok(out) => out,
            Err(CommandError::TimedOut(_)) => return Err(Refused(format!("removal {how} timed out after {ROOT_RMTREE_S} s"))),
            Err(CommandError::Io(e)) => return Err(Refused(format!("removal {how} did not run ({})", truncate_chars(&e, 200)))),
        };
        if done.returncode != 0 { return Err(Refused(format!("removal {how} refused: {}", first_line(&done)))); }
        if path_lexists(Path::new(path)) { return Err(Refused("bind dir still exists after removal".into())); }
        Ok(())
    }

    pub fn target(row: &Map<String, Value>, labels: &BTreeMap<String, String>) -> Result<String, Refused> {
        let bad = || Refused("fab.bind-path is not an absolute, normal path".into());
        let value = labels.get(BIND_LABEL).ok_or_else(bad)?;
        let trimmed = value.trim_end_matches('/');
        if !value.starts_with('/') || value.starts_with("//") || posix_normpath(value) != trimmed
            || trimmed.is_empty() || trimmed == "/" || value.contains(['\n', '\0']) { return Err(bad()); }
        let opts_obj = row.get("Options").and_then(Value::as_object);
        let (device, opts, driver) = (opts_obj.and_then(|o| o.get("device")), opts_obj.and_then(|o| o.get("o")), row.get("Driver"));
        if driver.and_then(Value::as_str) != Some("local") || !opts.and_then(Value::as_str).is_some_and(|o| o.split(',').any(|t| t == "bind")) {
            return Err(Refused(format!("the volume is not a local bind volume (driver {}, o {})", py_opt_val(driver), py_opt_val(opts))));
        }
        if !device.and_then(Value::as_str).is_some_and(|d| !d.starts_with("//") && posix_normpath(d) == trimmed) {
            return Err(Refused(format!("the volume binds {}, not the labeled directory", py_opt_val(device))));
        }
        Ok(trimmed.to_string())
    }

    pub fn unlinked(path: &str) -> Result<fs::Metadata, Refused> {
        let (mut here, mut last_st) = (String::new(), None);
        for part in path.trim_matches('/').split('/').filter(|p| !p.is_empty()) {
            here.push('/'); here.push_str(part);
            let st = match fs::symlink_metadata(&here) {
                Ok(m) => m,
                Err(e) if e.kind() == io::ErrorKind::NotFound => return Err(Refused(format!("{here} is absent"))),
                Err(e) => return Err(Refused(format!("{here} unreadable ({e})"))),
            };
            if st.file_type().is_symlink() { return Err(Refused(format!("{here} is a symlink, never followed"))); }
            last_st = Some(st);
        }
        let st = last_st.ok_or_else(|| Refused("it is not a directory".into()))?;
        if !st.file_type().is_dir() { return Err(Refused("it is not a directory".into())); }
        Ok(st)
    }

    pub fn inside(&self, runtime: &GcRuntime, path: &str) -> Result<String, Refused> {
        let real = realpath_posix(path);
        let mut homes = Vec::new();
        for c in [runtime.login_home.as_deref().or(runtime.home.as_deref()), runtime.home.as_deref()].into_iter().flatten() {
            if !c.is_empty() && !homes.iter().any(|h| h == c) { homes.push(c.to_string()); }
        }
        let real_homes: Vec<String> = homes.iter().map(|h| realpath_posix(h)).collect();
        let roots: Vec<String> = self.roots.iter().map(|r| realpath_posix(r)).collect();
        if roots.iter().any(|r| r == &real) { return Err(Refused("it is the bind root itself".into())); }
        let safe = roots.iter().filter(|r| {
            r.as_str() != "/" && !is_home_like(r) && !real_homes.iter().any(|h| h == *r || h.starts_with(&format!("{r}/")))
        });
        if !safe.clone().any(|r| real.starts_with(&format!("{r}/"))) {
            return Err(Refused("outside every node.gc_docker_bind_roots root".into()));
        }
        let real_slash = format!("{real}/");
        for entry in &self.never {
            let expand: Vec<&str> = if entry == "~" || entry.starts_with("~/") { homes.iter().map(String::as_str).collect() } else { vec![""] };
            for home in expand {
                let kept_raw = if !home.is_empty() { format!("{home}{}", &entry[1..]) } else { entry.clone() };
                let kept = kept_raw.trim_end_matches('/');
                for form in [kept.to_string(), realpath_posix(kept)] {
                    if fnmatch_case(&real_slash, &format!("{form}/*")) || format!("{form}/").starts_with(&real_slash) {
                        return Err(Refused(format!("node.gc_never covers {entry}")));
                    }
                }
            }
        }
        Ok(real)
    }

    pub fn shares(&self, path: &str, other: &str) -> bool {
        let t = other.trim_end_matches('/');
        let o = if t.is_empty() { "/" } else { t };
        if o == path || o.starts_with(&format!("{path}/")) { return true; }
        if !path.starts_with(&format!("{}/", o.trim_end_matches('/'))) { return false; }
        self.roots.iter().map(|r| realpath_posix(r)).filter(|r| path.starts_with(&format!("{r}/")))
            .any(|f| o == f || o.starts_with(&format!("{f}/")))
    }

    pub fn unshared(&self, runner: &dyn CommandRunner, path: &str, volume: &str) -> Result<(), Refused> {
        let Some(bin) = self.docker_bin.as_deref() else { return Ok(()) };
        let vols = listing(runner, bin, "volume", &["volume", "ls", "-q"], &["volume", "inspect"], false)
            .map_err(|e| Refused(format!("volumes unread ({})", truncate_chars(&e, 200))))?;
        for row in vols {
            let other = row.get("Name").and_then(Value::as_str);
            if other == Some(volume) { continue; }
            if let Some(dev) = row.get("Options").and_then(Value::as_object).and_then(|o| o.get("device")).and_then(Value::as_str) {
                if dev.starts_with('/') && self.shares(path, &realpath_posix(dev)) {
                    return Err(Refused(format!("volume {} still binds {dev}", other.unwrap_or("None"))));
                }
            }
        }
        let ctrs = listing(runner, bin, "container", &["ps", "-aq", "--no-trunc"], &["container", "inspect"], false)
            .map_err(|e| Refused(format!("containers unread ({})", truncate_chars(&e, 200))))?;
        for row in ctrs {
            for m in row.get("Mounts").and_then(Value::as_array).into_iter().flatten() {
                if let Some(src) = m.as_object().and_then(|o| o.get("Source")).and_then(Value::as_str) {
                    if src.starts_with('/') && self.shares(path, &realpath_posix(src)) {
                        let raw = row.get("Name").and_then(Value::as_str).filter(|s| !s.is_empty()).or_else(|| row.get("Id").and_then(Value::as_str)).unwrap_or("");
                        return Err(Refused(format!("container {} still mounts {src}", truncate_chars(raw, 40).trim_start_matches('/'))));
                    }
                }
            }
        }
        Ok(())
    }

    pub fn unmounted(mountinfo: &Path, path: &str) -> Result<(), Refused> {
        let (bytes, _) = read_no_follow(mountinfo, MAX_MOUNTINFO_BYTES, false).map_err(|e| Refused(format!("mount table unread ({e})")))?;
        for line in String::from_utf8_lossy(&bytes).lines() {
            let f: Vec<&str> = line.split_whitespace().collect();
            if f.len() > 4 {
                let pt = unescape_mountinfo(f[4]);
                if pt == path || pt.starts_with(&format!("{path}/")) { return Err(Refused(format!("{pt} is a mountpoint"))); }
            }
        }
        Ok(())
    }

    pub fn walk(path: &str, top: &fs::Metadata) -> Result<(u64, HashSet<(String, u64)>), Refused> {
        let (mut total, mut seen, mut files, mut stack) = (top.blocks().saturating_mul(512), HashSet::new(), HashSet::new(), vec![PathBuf::from(path)]);
        while let Some(here) = stack.pop() {
            let rd = fs::read_dir(&here).map_err(|e| Refused(format!("{} unreadable ({e})", here.display())))?;
            for entry in rd {
                let ep = entry.map_err(|e| Refused(format!("{} unreadable ({e})", here.display())))?.path();
                let st = fs::symlink_metadata(&ep).map_err(|e| Refused(format!("{} unreadable ({e})", here.display())))?;
                if st.file_type().is_symlink() { return Err(Refused(format!("{} is a symlink, never followed", ep.display()))); }
                if st.dev() != top.dev() { return Err(Refused(format!("{} is on another filesystem", ep.display()))); }
                if seen.insert((st.dev(), st.ino())) { total = total.saturating_add(st.blocks().saturating_mul(512)); }
                if st.file_type().is_dir() { stack.push(ep); }
                else if st.file_type().is_file() { files.insert((format!("{}:{}", dev_major(st.dev()), dev_minor(st.dev())), st.ino())); }
            }
        }
        Ok((total, files))
    }

    #[allow(clippy::too_many_arguments)]
    pub fn unlooped<F: FnMut(&str)>(&mut self, runner: &dyn CommandRunner, runtime: &GcRuntime, say: &mut F, path: &str, files: &HashSet<(String, u64)>, volume: &str, detach: &mut Option<Loops>) -> Result<(), Refused> {
        let reader = match detach.as_mut() {
            Some(l) => l,
            None => self.reader.get_or_insert_with(|| Loops::new(runtime)),
        };
        let links = reader.backing();
        if links.is_empty() { return Ok(()); }
        let ids = reader.identities(runner, runtime);
        let refused_reason = reader.refused.clone();
        let (mut mine, mut unsure) = (Vec::new(), Vec::new());
        for (name, text) in links {
            let backing = text.strip_suffix(DELETED).unwrap_or(&text);
            if backing.starts_with(&format!("{path}/")) || ids.as_ref().and_then(|m| m.get(&name)).is_some_and(|id| files.contains(id)) {
                mine.push((name, text));
            } else if ids.is_none() { unsure.push(name); }
        }
        if !unsure.is_empty() { return Err(Refused(format!("loop identities unread ({}) while {} bound", refused_reason.as_deref().unwrap_or("losetup"), unsure.join(", ")))); }
        if !mine.is_empty() {
            let Some(loops) = detach.as_mut() else {
                return Err(Refused(format!("{} bound to a file in it, node.gc_docker_detach_loops off", mine.iter().map(|(n, _)| n.as_str()).collect::<Vec<_>>().join(", "))));
            };
            let names: Vec<String> = mine.iter().map(|(n, _)| n.clone()).collect();
            loops.release(runner, runtime, say, volume, mine, Vec::new());
            let after = loops.backing();
            let still: Vec<&str> = names.iter().filter(|n| after.contains_key(n.as_str())).map(String::as_str).collect();
            if !still.is_empty() { return Err(Refused(format!("{} still bound to a file in it", still.join(", ")))); }
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn reap<F: FnMut(&str)>(&mut self, runner: &dyn CommandRunner, runtime: &GcRuntime, say: &mut F, volume: &str, row: &Map<String, Value>, labels: &BTreeMap<String, String>, dry: bool, detach: &mut Option<Loops>) -> u64 {
        let mut shown = truncate_chars(labels.get(BIND_LABEL).map(String::as_str).unwrap_or("None"), 200);
        let res: Result<(String, u64), Refused> = (|| {
            if self.roots.is_empty() { return Err(Refused("node.gc_docker_bind_roots is empty".into())); }
            let path = Self::target(row, labels)?;
            shown = path.clone();
            let top = Self::unlinked(&path)?;
            let path = self.inside(runtime, &path)?;
            Self::unmounted(&runtime.mountinfo, &path)?;
            if is_mountpoint(Path::new(&path)) { return Err(Refused("it is a mountpoint".into())); }
            self.unshared(runner, &path, volume)?;
            let (size, files) = Self::walk(&path, &top)?;
            if dry { say(&format!("class docker: [DRY] would remove bind dir {path} (volume {volume}, {size} bytes)")); return Ok((path, size)); }
            self.unlooped(runner, runtime, say, &path, &files, volume, detach)?;
            let again = Self::unlinked(&path)?;
            if (again.dev(), again.ino()) != (top.dev(), top.ino()) { return Err(Refused("it was replaced during the pass".into())); }
            self.remove(runner, runtime, &path, &top)?;
            Ok((path, size))
        })();
        match res {
            Ok((path, size)) => { if !dry { say(&format!("class docker: removed bind dir {path} (volume {volume}, {size} bytes)")); } size }
            Err(why) => { say(&format!("class docker: left bind dir {shown} (volume {volume}: {why})")); 0 }
        }
    }
}

// ---------------------------------------------------------------------------
// Sweep: labeled objects + optional retention
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SweepConfig {
    pub root: Option<PathBuf>, pub logs: PathBuf, pub hot: PathBuf, pub grace: i64, pub dry: bool,
    pub docker_bin: String, pub now: Option<i64>, pub retention: Option<RetentionConfig>,
    pub limits: Option<(i64, i64)>, pub loops: bool, pub bind_roots: Vec<String>, pub never: Vec<String>,
}

impl SweepConfig {
    pub fn new(root: Option<PathBuf>, logs: PathBuf, hot: PathBuf, grace: i64, dry: bool) -> Self {
        Self { root, logs, hot, grace, dry, docker_bin: "docker".into(), now: None, retention: None, limits: Some((0, 0)), loops: false, bind_roots: Vec::new(), never: Vec::new() }
    }
}

#[derive(Debug, Clone)]
enum CachedJobState { Known(JobState), Unread(String) }

pub fn sweep<F: FnMut(&str)>(cfg: &SweepConfig, runner: &dyn CommandRunner, runtime: &GcRuntime, say: &mut F) -> (u64, usize) {
    let now = cfg.now.unwrap_or_else(|| runtime.now());
    let real_root = cfg.root.as_ref().map(|r| realpath_posix(&r.to_string_lossy()));
    let (mut freed, mut failed, mut removed) = (0u64, 0usize, 0usize);
    let mut states: HashMap<String, CachedJobState> = HashMap::new();
    let mut detach = (cfg.loops && !cfg.dry).then(|| Loops::new(runtime));
    let mut binds = BindDirs::new(cfg.bind_roots.clone(), cfg.never.clone(), runtime, Some(cfg.docker_bin.clone()));

    for spec in KINDS {
        let rows = match listing(runner, &cfg.docker_bin, spec.kind, spec.list_argv, spec.inspect_argv, true) {
            Ok(r) => r,
            Err(e) => { say(&format!("class docker: UNKNOWN {} list unreadable ({}); no {}s or later kinds judged", spec.kind, truncate_chars(&e, 200), spec.kind)); return (freed, failed); }
        };
        for row in rows {
            let name = row.get(if spec.kind != "volume" { "Id" } else { "Name" }).and_then(Value::as_str);
            let labels = extract_labels(&row, spec.kind);
            let (Some(job), Some(name)) = (labels.get(LABEL).map(String::as_str).filter(|s| !s.is_empty()), name.filter(|s| !s.is_empty())) else { continue };
            let st = states.entry(job.to_string()).or_insert_with(|| match job_state(job, &cfg.logs, &cfg.hot) {
                Ok(js) => CachedJobState::Known(js), Err(e) => CachedJobState::Unread(e),
            }).clone();
            let short = truncate_chars(name, 12);
            let (age, why) = match st {
                CachedJobState::Known(JobState::Live) => continue,
                CachedJobState::Unread(msg) => { say(&format!("class docker: left {} {short} (job {job}: {msg})", spec.kind)); continue; }
                CachedJobState::Known(JobState::Terminal(ended)) => (now - ended, "job ended"),
                CachedJobState::Known(JobState::Unknown) => {
                    if !matches!((&real_root, labels.get(ROOT_LABEL).map(String::as_str)), (Some(rr), Some(lr)) if !lr.is_empty() && realpath_posix(lr) == *rr) { continue; }
                    let Some(born) = created_at_val(row.get(spec.created_field)) else {
                        say(&format!("class docker: left {} {short} (job {job} unknown here, creation time unread)", spec.kind));
                        continue;
                    };
                    (now - born, "job unknown to this root")
                }
            };
            if age < cfg.grace { continue; }
            let (until, note) = kept(&labels, created_at_val(row.get(spec.created_field)), cfg.limits);
            if until.is_some_and(|u| u.holds(now)) {
                say(&format!("class docker: kept {} {short} (job {job}: {})", spec.kind, note.as_deref().unwrap_or("")));
                continue;
            }
            let tail = match (&note, until) { (None, _) => String::new(), (Some(n), None) => format!("; {n}"), (Some(n), Some(_)) => format!("; {n} passed") };
            if spec.kind != "container" {
                match holders(runner, &cfg.docker_bin, spec.kind, name) {
                    Err(u) => { say(&format!("class docker: left {} {short} (job {job}: holders unread: {u})", spec.kind)); failed += 1; continue; }
                    Ok(held) if !held.is_empty() => {
                        let (holder, its_job) = &held[0];
                        let live = if matches!(states.get(its_job.as_str()), Some(CachedJobState::Known(JobState::Live))) { format!(" of live job {its_job}") } else { String::new() };
                        let more = if held.len() > 1 { format!(", +{} more", held.len() - 1) } else { String::new() };
                        say(&format!("class docker: left {} {short} (job {job}: held by container {holder}{live}{more})", spec.kind));
                        continue;
                    }
                    Ok(_) => {}
                }
            }
            let size = if spec.kind == "container" { row.get("SizeRw").and_then(Value::as_u64).unwrap_or(0) } else { 0 };
            if cfg.dry {
                say(&format!("class docker: [DRY] would remove {} {short} (job {job}, {why} {age}s ago{tail})", spec.kind));
                freed = freed.saturating_add(size); removed += 1;
                if spec.kind == "volume" && labels.contains_key(BIND_LABEL) { freed = freed.saturating_add(binds.reap(runner, runtime, say, name, &row, &labels, true, &mut detach)); }
                continue;
            }
            let snap = (spec.kind == "volume").then(|| detach.as_mut().map(|d| d.before(runner, runtime, &row))).flatten();
            let mut rm_words: Vec<String> = spec.remove_argv.iter().map(|s| (*s).to_string()).collect();
            rm_words.push(name.to_string());
            let (gone, reason) = match docker(runner, &cfg.docker_bin, &rm_words) {
                Ok(d) => (d.returncode == 0, first_line(&d)),
                Err(e) => (false, truncate_chars(&e.to_string(), 200)),
            };
            if gone {
                say(&format!("class docker: removed {} {short} (job {job}, {why} {age}s ago{tail})", spec.kind));
                freed = freed.saturating_add(size); removed += 1;
                if let (Some(d), Some(s)) = (detach.as_mut(), snap.as_ref()) { d.after(runner, runtime, say, name, s); }
                if spec.kind == "volume" && labels.contains_key(BIND_LABEL) { freed = freed.saturating_add(binds.reap(runner, runtime, say, name, &row, &labels, false, &mut detach)); }
            } else if spec.kind != "container" && IN_USE.iter().any(|w| reason.contains(w)) {
                say(&format!("class docker: left {} {short} (job {job}: in use at removal: {reason})", spec.kind));
            } else {
                say(&format!("class docker: FAILED to remove {} {short} (job {job}: {reason})", spec.kind));
                failed += 1;
            }
        }
    }
    if let Some(ref d) = detach { failed += d.finish(say); }
    if let Some(ref ret) = cfg.retention {
        let Some((mf, mfl, mr)) = retain(runner, runtime, &cfg.docker_bin, ret, cfg.dry, now, say, cfg.limits) else { return (freed, failed); };
        freed = freed.saturating_add(mf); failed += mfl; removed += mr;
    }
    say(&format!("class docker: {}{freed} bytes in {removed} tree(s)", if cfg.dry { "[DRY] would free " } else { "freed " }));
    (freed, failed)
}

// ---------------------------------------------------------------------------
// Retention: stale stamped containers, unused images, build cache, CLI
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct RetentionConfig {
    pub images: bool, pub image_min_age_h: u64, pub keep_per_repo: usize, pub pins: Vec<String>,
    pub builder_max_age_h: u64, pub builder_keep_gb: u64, pub stale_days: u64, pub stale_re: String,
}

#[derive(Debug, Clone)]
pub struct ImageInfo { pub id: String, pub tags: Vec<String>, pub born: Option<i64>, pub size: u64, pub layers: Vec<String> }

pub fn reclaimed(text: &str) -> Option<u64> {
    static TOTAL_RE: OnceLock<Regex> = OnceLock::new();
    let caps = TOTAL_RE.get_or_init(|| Regex::new(r"Total(?: reclaimed space)?:\s*([0-9.]+)\s*([kKMGTP]?i?B)\b").expect("valid static regex")).captures(text)?;
    let mult: f64 = match caps.get(2)?.as_str() {
        "B" => 1.0, "kB" | "KB" => 1e3, "MB" => 1e6, "GB" => 1e9, "TB" => 1e12, "PB" => 1e15,
        "KiB" => (1u64 << 10) as f64, "MiB" => (1u64 << 20) as f64, "GiB" => (1u64 << 30) as f64, "TiB" => (1u64 << 40) as f64,
        _ => return None,
    };
    let bytes = caps.get(1)?.as_str().parse::<f64>().ok()? * mult;
    (bytes.is_finite() && bytes >= 0.0 && bytes <= (u64::MAX as f64)).then_some(bytes as u64)
}

pub fn unique_bytes(idx: usize, images: &[ImageInfo]) -> u64 {
    let Some(img) = images.get(idx).filter(|i| !i.layers.is_empty()) else { return 0 };
    let (mut best, mut cap) = (0usize, None::<u64>);
    for (j, other) in images.iter().enumerate() {
        if j == idx || other.layers.is_empty() { continue; }
        let common = img.layers.iter().zip(&other.layers).take_while(|(a, b)| a == b).count();
        if common > best { best = common; cap = Some(other.size); }
        else if common == best && common > 0 { cap = Some(cap.unwrap_or(other.size).min(other.size)); }
    }
    if best == 0 { img.size } else { img.size.saturating_sub(cap.unwrap_or(0)) }
}

pub fn remove<F: FnMut(&str)>(runner: &dyn CommandRunner, docker_bin: &str, words: &[String], what: &str, dry: bool, say: &mut F) -> (bool, String) {
    if dry { say(&format!("class docker: [DRY] would remove {what}")); return (true, String::new()); }
    match docker(runner, docker_bin, words) {
        Ok(d) if d.returncode == 0 => { say(&format!("class docker: removed {what}")); (true, d.stdout) }
        Ok(d) => { say(&format!("class docker: FAILED to remove {what} ({})", first_line(&d))); (false, String::new()) }
        Err(e) => { say(&format!("class docker: FAILED to remove {what} ({})", truncate_chars(&e.to_string(), 200))); (false, String::new()) }
    }
}

#[allow(clippy::too_many_arguments)]
pub fn retain<F: FnMut(&str)>(
    runner: &dyn CommandRunner, runtime: &GcRuntime, docker_bin: &str, keep: &RetentionConfig,
    dry: bool, now: i64, say: &mut F, limits: Option<(i64, i64)>,
) -> Option<(u64, usize, usize)> {
    let (mut freed, mut failed, mut removed) = (0u64, 0usize, 0usize);
    if keep.images || keep.stale_days > 0 {
        let rows = match listing(runner, docker_bin, "container", &["ps", "-aq", "--no-trunc"], &["container", "inspect"], false) {
            Ok(r) => r,
            Err(e) => { say(&format!("class docker: UNKNOWN all-container list unreadable ({e}); no images or stale containers judged")); return None; }
        };
        let mut gone = HashSet::new();
        if keep.stale_days > 0 {
            let stamp = match compile_python_regex(&keep.stale_re) {
                Ok(r) => r,
                Err(e) => { say(&format!("class docker: UNKNOWN stale_re invalid ({e}); no images or stale containers judged")); return None; }
            };
            let stale_secs = i64::try_from(keep.stale_days).unwrap_or(i64::MAX / 86_400).saturating_mul(86_400);
            for row in &rows {
                let (Some(ident), Some(st)) = (row.get("Id").and_then(Value::as_str), row.get("State").and_then(Value::as_object)) else { continue };
                let name = row.get("Name").and_then(Value::as_str).unwrap_or("").trim_start_matches('/');
                if !stamp.is_match(name) || st.get("Status").and_then(Value::as_str) != Some("exited") || st.get("Running") != Some(&Value::Bool(false)) { continue; }
                let short = truncate_chars(ident, 12);
                let Some(ended) = st.get("FinishedAt").and_then(Value::as_str).and_then(known_time) else {
                    say(&format!("class docker: left container {short} ({name}: exit time unread)")); continue;
                };
                let age = now - ended;
                if age < stale_secs { continue; }
                let (until, note) = kept(&extract_labels(row, "container"), created_at_val(row.get("Created")), limits);
                if until.is_some_and(|u| u.holds(now)) { say(&format!("class docker: kept container {short} ({name}: {})", note.as_deref().unwrap_or(""))); continue; }
                let (ok, _) = remove(runner, docker_bin, &["rm".into(), "-v".into(), ident.into()], &format!("stale container {short} ({name}, exited {}d ago)", age / 86_400), dry, say);
                if ok { gone.insert(ident.to_string()); removed += 1; } else { failed += 1; }
            }
        }
        let mut used = HashSet::new();
        for row in &rows {
            if row.get("Id").and_then(Value::as_str).is_some_and(|id| gone.contains(id)) { continue; }
            let Some(img) = row.get("Image").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                say(&format!("class docker: UNKNOWN container {} names no image; no images judged", truncate_chars(&py_opt_val(row.get("Id")), 12)));
                return None;
            };
            used.insert(img.to_string());
        }
        if keep.images {
            let (f, fl, r) = images_pass(runner, runtime, docker_bin, keep, &used, dry, now, say)?;
            freed = freed.saturating_add(f); failed += fl; removed += r;
        }
    }
    let mut prunes = Vec::new();
    if keep.builder_max_age_h > 0 { prunes.push((vec!["--filter".into(), format!("until={}h", keep.builder_max_age_h)], format!("unused for {}h", keep.builder_max_age_h))); }
    if keep.builder_keep_gb > 0 { prunes.push((vec!["--max-used-space".into(), format!("{}gb", keep.builder_keep_gb)], format!("to at most {} GB", keep.builder_keep_gb))); }
    for (words, what) in prunes {
        if dry { say(&format!("class docker: [DRY] would prune build cache {what}")); continue; }
        let mut cmd = vec!["builder".into(), "prune".into(), "-f".into()];
        cmd.extend(words);
        match docker(runner, docker_bin, &cmd) {
            Ok(d) if d.returncode == 0 => {
                let got = reclaimed(&d.stdout);
                say(&format!("class docker: pruned build cache {what} ({})", got.map_or_else(|| "freed bytes unread".into(), |b| format!("freed {b} bytes"))));
                freed = freed.saturating_add(got.unwrap_or(0));
            }
            Ok(d) => { say(&format!("class docker: FAILED to prune build cache {what} ({})", first_line(&d))); failed += 1; }
            Err(e) => { say(&format!("class docker: FAILED to prune build cache {what} ({})", truncate_chars(&e.to_string(), 200))); failed += 1; }
        }
    }
    Some((freed, failed, removed))
}

#[allow(clippy::too_many_arguments)]
pub fn images_pass<F: FnMut(&str)>(
    runner: &dyn CommandRunner, runtime: &GcRuntime, docker_bin: &str, keep: &RetentionConfig,
    used: &HashSet<String>, dry: bool, now: i64, say: &mut F,
) -> Option<(u64, usize, usize)> {
    let rows = match listing(runner, docker_bin, "image", &["image", "ls", "-q", "--no-trunc"], &["image", "inspect"], false) {
        Ok(r) => r,
        Err(e) => { say(&format!("class docker: UNKNOWN image list unreadable ({e}); no images judged")); return None; }
    };
    let (mut images, mut unread) = (Vec::new(), 0usize);
    for row in rows {
        let Some(id) = row.get("Id").and_then(Value::as_str).filter(|s| !s.is_empty()) else { continue };
        let tags = row.get("RepoTags").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).filter(|t| !t.is_empty() && *t != "<none>:<none>").map(str::to_string).collect()).unwrap_or_default();
        let layers = row.get("RootFS").and_then(Value::as_object).and_then(|r| r.get("Layers")).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(str::to_string).collect()).unwrap_or_default();
        let born = row.get("Created").and_then(Value::as_str).and_then(known_time);
        if born.is_none() { unread += 1; }
        images.push(ImageInfo { id: id.into(), tags, born, size: row.get("Size").and_then(Value::as_u64).unwrap_or(0), layers });
    }
    let mut repos: HashMap<String, Vec<(i64, String)>> = HashMap::new();
    for img in &images {
        if let Some(born) = img.born {
            for tag in &img.tags { repos.entry(repo_of_tag(tag).into()).or_default().push((born, tag.clone())); }
        }
    }
    let mut newest = HashSet::new();
    for entries in repos.values_mut() {
        entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        newest.extend(entries.iter().take(keep.keep_per_repo).map(|(_, t)| t.clone()));
    }
    let mut pins: HashSet<String> = keep.pins.iter().cloned().collect();
    pins.extend(unit_named(&images, say, runtime.unit_dirs.as_deref(), runtime.home.as_deref()));
    let min_age_s = i64::try_from(keep.image_min_age_h).unwrap_or(i64::MAX / 3600).saturating_mul(3600);
    let mut order: Vec<usize> = (0..images.len()).collect();
    order.sort_by_key(|&i| images[i].born.unwrap_or(0));
    let (mut freed, mut failed, mut removed) = (0u64, 0usize, 0usize);
    for idx in order {
        let img = &images[idx];
        let Some(born) = img.born else { continue };
        if used.contains(&img.id) || pins.contains(&img.id) || now - born < min_age_s { continue; }
        let (hours, short) = ((now - born) / 3600, truncate_chars(img.id.rsplit(':').next().unwrap_or(&img.id), 12));
        let refs: Vec<&String> = img.tags.iter().filter(|t| !pins.contains(*t) && !newest.contains(*t)).collect();
        let whole = refs.len() == img.tags.len();
        let targets: Vec<(String, String)> = if !img.tags.is_empty() {
            refs.into_iter().map(|t| (t.clone(), format!("image {t} ({short}, {hours}h old)"))).collect()
        } else {
            vec![(img.id.clone(), format!("image {short} (untagged, {hours}h old)"))]
        };
        let mut deleted = !targets.is_empty() && whole;
        for (pos, (r, what)) in targets.iter().enumerate() {
            let (ok, out) = remove(runner, docker_bin, &["rmi".into(), r.clone()], what, dry, say);
            if !ok { failed += 1; deleted = false; continue; }
            removed += 1;
            if !dry && pos + 1 == targets.len() { deleted = deleted && out.contains(img.id.as_str()); }
        }
        if deleted { freed = freed.saturating_add(unique_bytes(idx, &images)); }
    }
    if unread > 0 { say(&format!("class docker: kept {unread} image(s) whose creation time is unread")); }
    Some((freed, failed, removed))
}

pub fn unit_named<F: FnMut(&str)>(images: &[ImageInfo], say: &mut F, dirs: Option<&[String]>, home: Option<&str>) -> HashSet<String> {
    let default_dirs: Vec<String> = UNIT_DIRS.iter().map(|s| (*s).to_string()).collect();
    let mut text = Vec::new();
    for top in dirs.unwrap_or(&default_dirs) {
        let mut stack = vec![home.map_or_else(|| PathBuf::from(top), |h| expand_path(top, Some(Path::new(h))))];
        while let Some(dir) = stack.pop() {
            let Ok(rd) = fs::read_dir(&dir) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let Ok(m) = fs::symlink_metadata(&p) else { continue };
                if m.file_type().is_dir() { stack.push(p); }
                else if m.file_type().is_file() {
                    let ns = e.file_name();
                    let s = ns.to_string_lossy();
                    if s.ends_with(".service") || s.ends_with(".conf") || s.ends_with(".env") {
                        if let Ok((b, _)) = read_no_follow(&p, MAX_UNIT_BYTES, false) { text.push(String::from_utf8_lossy(&b).into_owned()); }
                    }
                }
            }
        }
    }
    let blob = text.join("\n");
    let named: HashSet<String> = images.iter().flat_map(|i| &i.tags).filter(|t| matches_unit_tag(&blob, t)).cloned().collect();
    if !named.is_empty() { say(&format!("class docker: kept {} image name(s) a systemd unit runs", named.len())); }
    named
}

pub fn retention_of(text: &str) -> Result<Option<RetentionConfig>, String> {
    if text.is_empty() { return Ok(None); }
    let val: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
    let obj = val.as_object().ok_or_else(|| format!("keys are not {}", RETENTION_KEYS.join(", ")))?;
    let (mut got, mut want): (Vec<&str>, Vec<&str>) = (obj.keys().map(String::as_str).collect(), RETENTION_KEYS.to_vec());
    got.sort_unstable(); want.sort_unstable();
    if got != want { return Err(format!("keys are not {}", RETENTION_KEYS.join(", "))); }
    let bad_t = || "images, stale_re or pins has the wrong type".to_string();
    let images = obj.get("images").and_then(Value::as_bool).ok_or_else(bad_t)?;
    let stale_re = obj.get("stale_re").and_then(Value::as_str).ok_or_else(bad_t)?;
    let pins: Vec<String> = obj.get("pins").and_then(Value::as_array).ok_or_else(bad_t)?.iter().map(|v| v.as_str().map(str::to_string).ok_or_else(bad_t)).collect::<Result<_, _>>()?;
    let read_u64 = |k: &str| obj.get(k).and_then(Value::as_u64).ok_or_else(|| "an hour, day, count or GB setting is not a whole number >= 0".to_string());
    let (image_min_age_h, keep_per_repo, builder_max_age_h, builder_keep_gb, stale_days) = (
        read_u64("image_min_age_h")?,
        usize::try_from(read_u64("keep_per_repo")?).map_err(|_| "an hour, day, count or GB setting is not a whole number >= 0".to_string())?,
        read_u64("builder_max_age_h")?, read_u64("builder_keep_gb")?, read_u64("stale_days")?,
    );
    if compile_python_regex(stale_re)?.is_match("") { return Err("stale_re matches every container name".into()); }
    Ok(Some(RetentionConfig { images, image_min_age_h, keep_per_repo, pins, builder_max_age_h, builder_keep_gb, stale_days, stale_re: stale_re.into() }))
}

pub fn run_cli<F: FnMut(&str)>(argv: &[String], runner: &dyn CommandRunner, runtime: &GcRuntime, say: &mut F) -> i32 {
    if argv.len() < 5 { say("class docker: FAILED missing required arguments"); say("0 1"); return 1; }
    let Ok(grace) = argv[3].parse::<i64>() else { say("class docker: FAILED invalid grace seconds"); say("0 1"); return 1; };
    let dry = argv[4] == "1";
    let docker_bin = runtime.which("docker", None);
    if docker_bin.is_none() || !(runtime.docker_host.is_some() || runtime.docker_sock.exists()) {
        say(&format!("class docker: no docker {} on this node", if docker_bin.is_none() { "CLI" } else { "daemon socket" }));
        say("0 0");
        return 0;
    }
    let docker_bin = docker_bin.map(|p| p.to_string_lossy().into_owned()).unwrap_or_default();
    let mut bad = 0usize;
    let keep = retention_of(argv.get(5).map(String::as_str).unwrap_or("")).unwrap_or_else(|e| {
        say(&format!("class docker: FAILED to read the retention settings ({}); no images judged", truncate_chars(&e, 200)));
        bad += 1; None
    });
    let (w0, w1) = (argv.get(6).map(String::as_str).unwrap_or("0"), argv.get(7).map(String::as_str).unwrap_or("0"));
    let limits = if is_ascii_digits(w0) && is_ascii_digits(w1) {
        w0.parse::<i64>().ok().zip(w1.parse::<i64>().ok())
    } else { None };
    if limits.is_none() {
        say(&format!("class docker: FAILED to read the keep limits ({}); every fab.keep-until object is left", truncate_chars(&format!("{w0} {w1}"), 200)));
        bad += 1;
    }
    let bind_roots = match argv.get(9).map(String::as_str).filter(|s| !s.is_empty()) {
        None => Vec::new(),
        Some(raw) => parse_bind_roots(raw).unwrap_or_else(|e| {
            say(&format!("class docker: FAILED to read the bind roots ({}); no bind dir removed", truncate_chars(&e, 200)));
            bad += 1; Vec::new()
        }),
    };
    let never = argv.get(10).map(String::as_str).unwrap_or("").lines().filter(|l| !l.is_empty()).map(str::to_string).collect();
    let cfg = SweepConfig {
        root: (!argv[0].is_empty()).then(|| PathBuf::from(&argv[0])), logs: PathBuf::from(&argv[1]), hot: PathBuf::from(&argv[2]),
        grace, dry, docker_bin, now: runtime.now_override, retention: keep, limits,
        loops: argv.get(8).is_some_and(|s| s == "1"), bind_roots, never,
    };
    let (freed, failed) = sweep(&cfg, runner, runtime, say);
    say(&format!("{} {}", if dry { 0 } else { freed }, failed + bad));
    0
}

fn parse_bind_roots(raw: &str) -> Result<Vec<String>, String> {
    let err = || "not a list of absolute directories other than /".to_string();
    let val: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
    val.as_array().ok_or_else(err)?.iter().map(|v| {
        let r = v.as_str().ok_or_else(err)?;
        if !r.starts_with('/') || r.starts_with("//") || matches!(posix_normpath(r).as_str(), "/" | "//") { Err(err()) } else { Ok(r.into()) }
    }).collect()
}

// ---------------------------------------------------------------------------
// Internal pure helpers
// ---------------------------------------------------------------------------

fn dev_major(dev: u64) -> u64 { ((dev >> 8) & 0x0000_0fff) | ((dev >> 32) & 0xffff_f000) }
fn dev_minor(dev: u64) -> u64 { (dev & 0x0000_00ff) | ((dev >> 12) & 0xffff_ff00) }
fn truncate_chars(s: &str, n: usize) -> String { s.chars().take(n).collect() }
fn is_ascii_digits(s: &str) -> bool { !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()) }
fn is_maj_min(s: &str) -> bool { s.split_once(':').is_some_and(|(a, b)| is_ascii_digits(a) && is_ascii_digits(b)) }
fn path_lexists(path: &Path) -> bool { fs::symlink_metadata(path).is_ok() }

fn py_opt_val(v: Option<&Value>) -> String {
    match v {
        None | Some(Value::Null) => "None".into(), Some(Value::String(s)) => s.clone(),
        Some(Value::Bool(true)) => "True".into(), Some(Value::Bool(false)) => "False".into(),
        Some(o) => o.to_string(),
    }
}

fn extract_labels(row: &Map<String, Value>, kind: &str) -> BTreeMap<String, String> {
    let raw = if kind == "container" { row.get("Config").and_then(Value::as_object).and_then(|c| c.get("Labels")) } else { row.get("Labels") };
    raw.and_then(Value::as_object).map(|o| o.iter().filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.into()))).collect()).unwrap_or_default()
}

fn repo_of_tag(tag: &str) -> &str {
    if tag.rsplit('/').next().unwrap_or(tag).contains(':') { tag.rsplit_once(':').map_or(tag, |(r, _)| r) } else { tag }
}

fn is_home_like(path: &str) -> bool {
    path == "/root" || ["/home", "/Users", "/var/home"].iter().any(|p| {
        path == *p || path.strip_prefix(p).and_then(|s| s.strip_prefix('/')).is_some_and(|r| !r.is_empty() && !r.contains('/'))
    })
}

pub fn posix_normpath(path: &str) -> String {
    if path.is_empty() { return ".".into(); }
    let init = if !path.starts_with('/') { 0 } else if path.starts_with("//") && !path.starts_with("///") { 2 } else { 1 };
    let mut comps = Vec::new();
    for c in path.split('/').filter(|c| !c.is_empty() && *c != ".") {
        if c != ".." || (init == 0 && comps.is_empty()) || comps.last() == Some(&"..") { comps.push(c); }
        else if !comps.is_empty() { comps.pop(); }
    }
    let out = format!("{}{}", "/".repeat(init), comps.join("/"));
    if out.is_empty() { ".".into() } else { out }
}

fn realpath_posix(path: &str) -> String {
    if path.is_empty() { return String::new(); }
    if let Ok(c) = fs::canonicalize(path) { return c.to_string_lossy().into_owned(); }
    let norm = posix_normpath(path);
    let (mut tail, mut cur) = (Vec::new(), PathBuf::from(&norm));
    loop {
        if let Ok(mut c) = fs::canonicalize(&cur) {
            for seg in tail.into_iter().rev() { c.push(seg); }
            return posix_normpath(&c.to_string_lossy());
        }
        match (cur.file_name(), cur.parent()) {
            (Some(n), Some(p)) => { tail.push(n.to_string_lossy().into_owned()); cur = p.to_path_buf(); }
            _ => return norm,
        }
    }
}

fn is_mountpoint(path: &Path) -> bool {
    let Ok(s1) = fs::symlink_metadata(path) else { return false };
    if s1.file_type().is_symlink() { return false; }
    fs::symlink_metadata(path.parent().unwrap_or(path)).is_ok_and(|s2| s1.dev() != s2.dev() || s1.ino() == s2.ino())
}

fn unescape_mountinfo(input: &str) -> String {
    let (b, mut out, mut i) = (input.as_bytes(), Vec::with_capacity(input.len()), 0);
    while i < b.len() {
        if b[i] == b'\\' && i + 3 < b.len() && b[i + 1..i + 4].iter().all(|c| (b'0'..=b'7').contains(c)) {
            let v = ((b[i + 1] - b'0') as u16) * 64 + ((b[i + 2] - b'0') as u16) * 8 + ((b[i + 3] - b'0') as u16);
            if v <= 255 { out.push(v as u8); i += 4; continue; }
        }
        out.push(b[i]); i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn matches_unit_tag(blob: &str, tag: &str) -> bool {
    if tag.is_empty() { return false; }
    let left_bad = |c: char| c.is_alphanumeric() || "_./:-".contains(c);
    let right_bad = |c: char| c.is_alphanumeric() || "_.:-".contains(c);
    blob.match_indices(tag).any(|(s, _)| {
        blob[..s].chars().next_back().is_none_or(|c| !left_bad(c)) && blob[s + tag.len()..].chars().next().is_none_or(|c| !right_bad(c))
    })
}

/// A shell `case` pattern match: `*` and `?` match any character, `/` included (fnmatch with no FNM_PATHNAME).
pub(crate) fn fnmatch_case(text: &str, pattern: &str) -> bool {
    enum Tok { Star, Any, Lit(char), Class(bool, Vec<(char, char)>) }
    let (pc, mut toks, mut i): (Vec<char>, Vec<Tok>, usize) = (pattern.chars().collect(), Vec::new(), 0);
    while i < pc.len() {
        match pc[i] {
            '*' => { if !matches!(toks.last(), Some(Tok::Star)) { toks.push(Tok::Star); } i += 1; }
            '?' => { toks.push(Tok::Any); i += 1; }
            '[' => {
                let mut j = i + 1;
                let neg = j < pc.len() && pc[j] == '!';
                if neg { j += 1; }
                if j < pc.len() && pc[j] == ']' { j += 1; }
                while j < pc.len() && pc[j] != ']' { j += 1; }
                if j >= pc.len() { toks.push(Tok::Lit('[')); i += 1; } else {
                    let (sl, mut ranges, mut k) = (&pc[i + 1 + usize::from(neg)..j], Vec::new(), 0);
                    while k < sl.len() {
                        if k + 2 < sl.len() && sl[k + 1] == '-' { ranges.push((sl[k], sl[k + 2])); k += 3; }
                        else { ranges.push((sl[k], sl[k])); k += 1; }
                    }
                    toks.push(Tok::Class(neg, ranges)); i = j + 1;
                }
            }
            c => { toks.push(Tok::Lit(c)); i += 1; }
        }
    }
    let tc: Vec<char> = text.chars().collect();
    let mut dp = vec![false; tc.len() + 1];
    dp[0] = true;
    for tok in &toks {
        let mut next = vec![false; tc.len() + 1];
        match tok {
            Tok::Star => { let mut seen = false; for j in 0..=tc.len() { seen |= dp[j]; next[j] = seen; } }
            Tok::Any => for j in 0..tc.len() { if dp[j] { next[j + 1] = true; } },
            Tok::Lit(c) => for j in 0..tc.len() { if dp[j] && tc[j] == *c { next[j + 1] = true; } },
            Tok::Class(neg, rs) => for j in 0..tc.len() { if dp[j] && (rs.iter().any(|&(a, b)| tc[j] >= a && tc[j] <= b) != *neg) { next[j + 1] = true; } },
        }
        dp = next;
    }
    dp[tc.len()]
}

#[cfg(test)]
mod prod_panic_audit_tests {
    use super::*;

    #[test]
    fn prod_panic_audit_created_at_rejects_multibyte_utf8() {
        assert_eq!(created_at("2026-01-01T00:00:0éZ"), None);
    }

    #[test]
    fn open_record_rejects_path_traversal_keys_and_suffixes() {
        let base = std::env::temp_dir().join(format!("g5-docker-gc-openrec-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let logs = base.join("logs");
        fs::create_dir_all(&logs).unwrap();
        fs::write(base.join("victim.spec"), "{}").unwrap();
        fs::write(logs.join("ok.spec"), "{}").unwrap();

        for (k, e) in [
            ("../victim", ".spec"),
            ("/etc/passwd", ""),
            ("a/b", ".spec"),
            (r"a\b", ".spec"),
            ("..", ""),
            (".", ""),
            ("", ".spec"),
            ("ok", "/../victim"),
            ("ok\0bad", ".spec"),
        ] {
            let err = open_record(&logs, k, e).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidInput, "must refuse ({k:?}, {e:?})");
        }
        assert!(open_record(&logs, "ok", ".spec").unwrap().is_some());
        let _ = fs::remove_dir_all(&base);
    }
}
