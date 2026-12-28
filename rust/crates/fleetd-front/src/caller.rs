
use fleetd_infra::account::{self, Account};
use fleetd_infra::shell::normpath;
use serde_json::{Map, Value};
#[cfg(target_os = "linux")]
use std::collections::HashMap;
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, PartialEq, Eq)]
pub struct Unreadable(pub &'static str);

/// The caller's environment (as an object of strings) and its working directory.
#[derive(Debug)]
pub struct Caller {
    pub env: Map<String, Value>,
    pub cwd: String,
}

impl Caller {
    pub fn fleet_home(&self, uid: u32) -> Option<PathBuf> {
        self.fleet_home_with(uid, account::home)
    }

    pub fn is_under(&self, home: &Path, uid: u32) -> bool {
        self.fleet_home(uid)
            .is_some_and(|asked| same_home(&asked, home, real_home))
    }

    fn fleet_home_with(
        &self,
        uid: u32,
        account_home: impl FnOnce(Account<'_>) -> io::Result<Option<OsString>>,
    ) -> Option<PathBuf> {
        let named = self
            .env
            .get("FLEET_HOME")
            .or_else(|| self.env.get("MELD_HOME"));
        let value = match named {
            Some(value) => snapshot_path(value.as_str()?)?,
            None => "",
        };
        let default = value.is_empty();
        let value = self.expand_user(if default { "~" } else { value }, uid, account_home)?;
        let path = if default {
            Path::new(&value).join(".fleet")
        } else {
            let path = Path::new(&value);
            let absolute = if path.is_absolute() {
                path.to_path_buf()
            } else {
                let cwd = Path::new(snapshot_path(&self.cwd)?);
                if !cwd.is_absolute() {
                    return None;
                }
                cwd.join(path)
            };
            PathBuf::from(normpath(absolute.to_str()?))
        };
        Some(path)
    }

    fn expand_user(
        &self,
        value: &str,
        uid: u32,
        account_home: impl FnOnce(Account<'_>) -> io::Result<Option<OsString>>,
    ) -> Option<String> {
        let Some(rest) = value.strip_prefix('~') else {
            return Some(value.to_owned());
        };
        let (user, tail) = rest.split_at(rest.find('/').unwrap_or(rest.len()));
        let home = match (user, self.env.get("HOME")) {
            ("", Some(home)) => snapshot_path(home.as_str()?)?.to_owned(),
            _ => {
                let account = if user.is_empty() {
                    Account::Uid(uid)
                } else {
                    Account::Name(user)
                };
                let Some(home) = account_home(account).ok()? else {
                    return Some(value.to_owned());
                };
                home.into_string().ok()?
            }
        };
        let expanded = format!("{}{tail}", home.trim_end_matches('/'));
        Some(if expanded.is_empty() {
            "/".into()
        } else {
            expanded
        })
    }
}

fn snapshot_path(value: &str) -> Option<&str> {
    // The wire snapshot decodes lossily. A replacement character cannot prove an estate spelling.
    (!value.contains(['\0', '\u{fffd}'])).then_some(value)
}

fn same_home(asked: &Path, resident: &Path, realpath: impl Fn(&Path) -> Option<String>) -> bool {
    asked.as_os_str() == resident.as_os_str()
        || realpath(asked).is_some_and(|asked| realpath(resident).as_ref() == Some(&asked))
}

fn real_home(path: &Path) -> Option<String> {
    let absolute = std::path::absolute(path).ok()?;
    fleetd_hooks::facts::realpath(absolute.to_str()?).ok()
}

/// Read the process at `pid`: its environment and cwd, or why not.
#[cfg(not(target_os = "macos"))]
pub fn read(pid: i32) -> Result<Caller, Unreadable> {
    if pid <= 0 {
        return Err(Unreadable("ProcessLookupError"));
    }
    #[cfg(target_os = "linux")]
    {
        read_proc_dir(&format!("/proc/{pid}"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        if pid == std::process::id() as i32 {
            let cwd = std::env::current_dir().map_err(|e| named(&e))?;
            let mut env = Map::new();
            for (k, v) in std::env::vars_os() {
                env.insert(
                    k.to_string_lossy().into_owned(),
                    Value::String(v.to_string_lossy().into_owned()),
                );
            }
            return Ok(Caller {
                env,
                cwd: cwd.to_string_lossy().into_owned(),
            });
        }
        Err(Unreadable("FileNotFoundError"))
    }
}

/// Read the process at `pid`: its environment and cwd via XNU `PROC_PIDTBSDINFO` /
/// `PROC_PIDVNODEPATHINFO` / `KERN_PROCARGS2`, or why not.
#[cfg(target_os = "macos")]
pub fn read(pid: i32) -> Result<Caller, Unreadable> {
    let Some(pid_u32) = u32::try_from(pid).ok().filter(|&p| p > 0) else {
        return Err(Unreadable("ProcessLookupError"));
    };
    let (cwd, pairs) = fleetd_infra::proc::process_cwd_and_env(pid_u32).map_err(|e| named(&e))?;
    let mut env = Map::new();
    for (name, value) in pairs {
        env.insert(name, Value::String(value));
    }
    Ok(Caller {
        env,
        cwd: cwd.to_string_lossy().into_owned(),
    })
}

#[cfg(not(target_os = "macos"))]
pub fn env_of(pid: i32, uid: u32, keep: impl Fn(&str) -> bool) -> Option<Map<String, Value>> {
    if pid <= 0 {
        return None;
    }
    #[cfg(target_os = "linux")]
    {
        let proc_dir = format!("/proc/{pid}");
        let env_meta = stat_environ(&proc_dir).ok()?;
        let before = proc_identity(&proc_dir).ok()?;
        let cached = lookup_proc_environ(proc_environ_cache(), &proc_dir, &before, env_meta);
        if let Some(hit) = cached {
            let euid_ok = match hit.verified_euid {
                Some(euid) => euid == uid,
                None => {
                    let status = std::fs::read_to_string(format!("{proc_dir}/status")).ok()?;
                    let euid = effective_uid(&status)?;
                    if proc_identity(&proc_dir).ok()? != before {
                        return None;
                    }
                    record_verified_euid(&proc_dir, &before, env_meta, euid);
                    euid == uid
                }
            };
            if !euid_ok || hit.raw.is_empty() {
                return None;
            }
            return Some(environ_of(&hit.raw, keep));
        }
        let status = std::fs::read_to_string(format!("{proc_dir}/status")).ok()?;
        if effective_uid(&status) != Some(uid) {
            return None;
        }
        let raw = fleetd_infra::fs::read_regular(Path::new(&format!("{proc_dir}/environ"))).ok()?;
        if proc_identity(&proc_dir).ok()? != before {
            return None;
        }
        let env = (!raw.is_empty()).then(|| environ_of(&raw, keep));
        insert_proc_environ(proc_environ_cache(), &proc_dir, before, env_meta, raw, Some(uid));
        env
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (uid, keep);
        None
    }
}

/// Same-uid proof with no requested environment variables (e.g. keyless `settings.cli_read`):
/// verifies `euid == uid` and a non-empty `/proc/<pid>/environ` by reading at most 1 byte,
/// without reading the full ~10 KiB environ or inserting ephemeral CLI PIDs into `PROC_ENVIRON_CACHE`.
#[cfg(not(target_os = "macos"))]
pub fn same_uid_alive(pid: i32, uid: u32) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        same_uid_alive_in(&format!("/proc/{pid}"), uid)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = uid;
        false
    }
}

#[cfg(target_os = "linux")]
fn same_uid_alive_in(proc_dir: &str, uid: u32) -> bool {
    use std::io::Read as _;
    let Ok(env_meta) = stat_environ(proc_dir) else {
        return false;
    };
    let Ok(before) = proc_identity(proc_dir) else {
        return false;
    };
    if let Some(hit) = lookup_proc_environ(proc_environ_cache(), proc_dir, &before, env_meta) {
        if hit.verified_euid == Some(uid) {
            return !hit.raw.is_empty();
        }
    }
    // fail-open-allow: FAIL-CLOSED: an unread peer status fails same-uid proof (returns false)
    let Ok(status) = std::fs::read_to_string(format!("{proc_dir}/status")) else {
        return false;
    };
    if effective_uid(&status) != Some(uid) {
        return false;
    }
    // fail-open-allow: FAIL-CLOSED: an unread peer environ fails same-uid proof (returns false)
    let Ok(mut f) = fleetd_infra::fs::open_no_follow(
        Path::new(&format!("{proc_dir}/environ")),
        std::fs::OpenOptions::new().read(true),
        false,
    ) else {
        return false;
    };
    let mut byte = [0u8; 1];
    let non_empty = matches!(f.read(&mut byte), Ok(1));
    if !non_empty {
        return false;
    }
    proc_identity(proc_dir).is_ok_and(|after| after == before)
}

#[cfg(target_os = "macos")]
pub fn same_uid_alive(pid: i32, uid: u32) -> bool {
    env_of(pid, uid, |_: &str| false).is_some()
}

/// The names `keep` admits from the environment of the process at `pid` on macOS, verified against
/// `uid` and bracketed by `PROC_PIDTBSDINFO` start time.
#[cfg(target_os = "macos")]
pub fn env_of(pid: i32, uid: u32, keep: impl Fn(&str) -> bool) -> Option<Map<String, Value>> {
    let pid_u32 = u32::try_from(pid).ok().filter(|&p| p > 0)?;
    let pairs = fleetd_infra::proc::process_env_for_uid(pid_u32, uid).ok()?;
    if pairs.is_empty() {
        return None;
    }
    let mut env = Map::new();
    for (name, value) in pairs {
        if keep(&name) {
            env.insert(name, Value::String(value));
        }
    }
    Some(env)
}

/// The effective uid in /proc/<pid>/status (`Uid:` real, effective, saved, filesystem).
#[cfg(any(target_os = "linux", test))]
fn effective_uid(status: &str) -> Option<u32> {
    let uids = status.lines().find_map(|l| l.strip_prefix("Uid:"))?;
    uids.split_whitespace().nth(1)?.parse().ok()
}

#[cfg(any(target_os = "linux", test))]
fn environ(raw: &[u8]) -> Map<String, Value> {
    environ_of(raw, |_| true)
}

/// [`environ`] of the names `keep` admits.
#[cfg(any(target_os = "linux", test))]
fn environ_of(raw: &[u8], keep: impl Fn(&str) -> bool) -> Map<String, Value> {
    let mut env = Map::new();
    for row in raw.split(|b| *b == 0) {
        if let Some(eq) = row.iter().position(|b| *b == b'=') {
            let name = String::from_utf8_lossy(&row[..eq]);
            if keep(&name) {
                env.insert(name.into_owned(), Value::String(String::from_utf8_lossy(&row[eq + 1..]).into_owned()));
            }
        }
    }
    env
}

const PROC_ENVIRON_CACHE_MAX_ENTRIES: usize = 4096;
const PROC_ENVIRON_CACHE_MAX_BYTES: usize = 32 * 1024 * 1024;
#[cfg(target_os = "linux")]
const PROC_NANOS_PER_SEC: i128 = 1_000_000_000;

/// Process identity read in one `/proc/<pid>/stat` read: `start_ticks` (field 22) catches PID reuse,
/// while optional `startstack` (field 28) and `comm` catch in-place `execve` on the same PID.
#[cfg(target_os = "linux")]
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcIdentity {
    start_ticks: u64,
    startstack: Option<u64>,
    comm: String,
}

/// Zero-`rchar` metadata stamp of `<proc_dir>/environ`: refuses symlinks, verifies ownership/mode on
/// real `/proc/<pid>`, and also tracks `(dev, ino, len, mtime, ctime)` for synthetic non-`/proc/` dirs.
/// Left as its own shape on purpose: it carries `uid` and `mode` (the ownership/mode check on real
/// `/proc/<pid>`) plus a `fake_stamp` for synthetic dirs, which the canonical `FileStamp` does not.
#[cfg(target_os = "linux")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct EnvironMeta {
    uid: u32,
    mode: u32,
    fake_stamp: Option<(u64, u64, u64, i128, i128)>,
}

#[cfg(target_os = "linux")]
struct ProcEnvironEntry {
    tick: u64,
    ident: ProcIdentity,
    meta: EnvironMeta,
    /// As the kernel gave it: each reader makes its own map anyway, and a map of it is three times the bytes.
    raw: Arc<[u8]>,
    verified_euid: Option<u32>,
    approx_bytes: usize,
}

#[cfg(target_os = "linux")]
#[derive(Default)]
struct ProcEnvironCache {
    tick: u64,
    total_bytes: usize,
    entries: HashMap<String, ProcEnvironEntry>,
}

#[cfg(target_os = "linux")]
static PROC_ENVIRON_CACHE: OnceLock<Mutex<ProcEnvironCache>> = OnceLock::new();

#[cfg(target_os = "linux")]
fn proc_environ_cache() -> &'static Mutex<ProcEnvironCache> {
    PROC_ENVIRON_CACHE.get_or_init(|| Mutex::new(ProcEnvironCache::default()))
}

/// Live heap census reading for [`ProcEnvironCache::entries`], registered in `heap::register_front`.
pub(crate) fn proc_environ_cache_reading() -> fleetd_infra::heap::Reading {
    let r = fleetd_infra::heap::Reading::new(
        "front.caller.proc_environ",
        "caller.rs:ProcEnvironCache::entries",
        "caller.PROC_ENVIRON_CACHE_MAX",
    )
    .bound(PROC_ENVIRON_CACHE_MAX_ENTRIES)
    .bound_bytes(PROC_ENVIRON_CACHE_MAX_BYTES as u64);
    #[cfg(target_os = "linux")]
    {
        let Some(cache) = PROC_ENVIRON_CACHE.get() else {
            return r.entries(0).bytes(0);
        };
        r.read(cache, |r, c| {
            r.entries(c.entries.len()).bytes(c.total_bytes as u64).estimate()
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        r.entries(0).bytes(0)
    }
}

/// own-stamp: /proc/environ: a stamp of its own where the path is not /proc
#[cfg(target_os = "linux")]
fn stat_environ(proc_dir: &str) -> Result<EnvironMeta, Unreadable> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = std::fs::symlink_metadata(format!("{proc_dir}/environ")).map_err(|e| named(&e))?;
    if !meta.file_type().is_file() {
        return Err(Unreadable("OSError"));
    }
    let fake_stamp = if !proc_dir.starts_with("/proc/") {
        let mtime_ns = i128::from(meta.mtime()) * PROC_NANOS_PER_SEC + i128::from(meta.mtime_nsec());
        let ctime_ns = i128::from(meta.ctime()) * PROC_NANOS_PER_SEC + i128::from(meta.ctime_nsec());
        Some((meta.dev(), meta.ino(), meta.len(), mtime_ns, ctime_ns))
    } else {
        None
    };
    Ok(EnvironMeta {
        uid: meta.uid(),
        mode: meta.mode(),
        fake_stamp,
    })
}

#[cfg(target_os = "linux")]
struct CachedProcEnviron {
    raw: Arc<[u8]>,
    verified_euid: Option<u32>,
}

#[cfg(target_os = "linux")]
fn lookup_proc_environ(
    cache: &Mutex<ProcEnvironCache>,
    proc_dir: &str,
    ident: &ProcIdentity,
    meta: EnvironMeta,
) -> Option<CachedProcEnviron> {
    let mut cache = cache.lock().unwrap_or_else(|e| e.into_inner());
    let matches = cache
        .entries
        .get(proc_dir)
        .is_some_and(|e| e.ident == *ident && e.meta == meta);
    if !matches {
        return None;
    }
    cache.tick = cache.tick.wrapping_add(1);
    let tick = cache.tick;
    let entry = cache.entries.get_mut(proc_dir)?;
    entry.tick = tick;
    Some(CachedProcEnviron {
        raw: Arc::clone(&entry.raw),
        verified_euid: entry.verified_euid,
    })
}

#[cfg(target_os = "linux")]
fn record_verified_euid(proc_dir: &str, ident: &ProcIdentity, meta: EnvironMeta, euid: u32) {
    let mut cache = proc_environ_cache().lock().unwrap_or_else(|e| e.into_inner());
    if let Some(entry) = cache.entries.get_mut(proc_dir) {
        if entry.ident == *ident && entry.meta == meta {
            entry.verified_euid = Some(euid);
        }
    }
}

#[cfg(target_os = "linux")]
fn insert_proc_environ(
    cache: &Mutex<ProcEnvironCache>,
    proc_dir: &str,
    ident: ProcIdentity,
    meta: EnvironMeta,
    raw: Vec<u8>,
    verified_euid: Option<u32>,
) {
    let approx_bytes = 128
        + proc_dir.len()
        + ident.comm.capacity()
        + raw.len();
    if approx_bytes > PROC_ENVIRON_CACHE_MAX_BYTES / 2 {
        return;
    }
    let mut cache_guard = cache.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(old) = cache_guard.entries.remove(proc_dir) {
        cache_guard.total_bytes = cache_guard.total_bytes.saturating_sub(old.approx_bytes);
    }
    if cache_guard.entries.len() >= PROC_ENVIRON_CACHE_MAX_ENTRIES
        || cache_guard.total_bytes.saturating_add(approx_bytes) > PROC_ENVIRON_CACHE_MAX_BYTES
    {
        let candidates: Vec<(String, u64)> = cache_guard
            .entries
            .iter()
            .map(|(k, e)| (k.clone(), e.tick))
            .collect();
        drop(cache_guard);
        let dead: Vec<(String, u64)> = candidates
            .into_iter()
            .filter(|(k, _)| std::fs::symlink_metadata(k).is_err())
            .collect();
        cache_guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        for (k, tick) in dead {
            if cache_guard.entries.get(&k).is_some_and(|e| e.tick == tick) {
                if let Some(old) = cache_guard.entries.remove(&k) {
                    cache_guard.total_bytes = cache_guard.total_bytes.saturating_sub(old.approx_bytes);
                }
            }
        }
    }
    while cache_guard.entries.len() >= PROC_ENVIRON_CACHE_MAX_ENTRIES
        || cache_guard.total_bytes.saturating_add(approx_bytes) > PROC_ENVIRON_CACHE_MAX_BYTES
    {
        let Some(oldest) = cache_guard
            .entries
            .iter()
            .min_by_key(|(_, e)| e.tick)
            .map(|(k, _)| k.clone())
        else {
            break;
        };
        if let Some(old) = cache_guard.entries.remove(&oldest) {
            cache_guard.total_bytes = cache_guard.total_bytes.saturating_sub(old.approx_bytes);
        }
    }
    cache_guard.tick = cache_guard.tick.wrapping_add(1);
    let tick = cache_guard.tick;
    cache_guard.total_bytes = cache_guard.total_bytes.saturating_add(approx_bytes);
    cache_guard.entries.insert(
        proc_dir.to_owned(),
        ProcEnvironEntry {
            tick,
            ident,
            meta,
            raw: raw.into(),
            verified_euid,
            approx_bytes,
        },
    );
}

#[cfg(target_os = "linux")]
fn read_proc_dir(proc_dir: &str) -> Result<Caller, Unreadable> {
    read_proc_dir_through(proc_environ_cache(), proc_dir)
}

#[cfg(target_os = "linux")]
fn read_proc_dir_through(cache: &Mutex<ProcEnvironCache>, proc_dir: &str) -> Result<Caller, Unreadable> {
    // Warm path: read live cwd (0 rchar), stat environ (0 rchar, refuses symlinks), then read stat ONCE.
    // Because any cached entry was populated under a full before==after bracket, seeing the exact same
    // (start_ticks, startstack, comm) after read_link(cwd) proves the process stayed the same across cwd.
    let cwd = std::fs::read_link(format!("{proc_dir}/cwd")).map_err(|e| named(&e))?;
    let env_meta = stat_environ(proc_dir)?;
    let before = proc_identity(proc_dir).map_err(|e| named(&e))?;
    if let Some(hit) = lookup_proc_environ(cache, proc_dir, &before, env_meta) {
        return Ok(Caller {
            env: environ(&hit.raw),
            cwd: cwd.to_string_lossy().into_owned(),
        });
    }
    let raw = fleetd_infra::fs::read_regular(Path::new(&format!("{proc_dir}/environ")))
        .map_err(|e| named(&e))?;
    let cwd_fresh = std::fs::read_link(format!("{proc_dir}/cwd")).map_err(|e| named(&e))?;
    if proc_identity(proc_dir).map_err(|e| named(&e))? != before {
        return Err(Unreadable("ProcessLookupError"));
    }
    let env_map = environ(&raw);
    insert_proc_environ(cache, proc_dir, before, env_meta, raw, None);
    Ok(Caller {
        env: env_map,
        cwd: cwd_fresh.to_string_lossy().into_owned(),
    })
}

/// Read the process identity from `/proc/<pid>/stat` in a single read (refusing symlinked `stat`):
/// `comm`, field 22 `starttime` (clock ticks since boot), and optional field 28 `startstack`.
#[cfg(target_os = "linux")]
fn proc_identity(proc_dir: &str) -> io::Result<ProcIdentity> {
    let bytes = fleetd_infra::fs::read_regular(Path::new(&format!("{proc_dir}/stat")))?;
    let stat = String::from_utf8(bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let (prefix, rest) = stat
        .rsplit_once(')')
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stat has no comm"))?;
    let comm = prefix
        .split_once('(')
        .map(|(_, c)| c.to_owned())
        .unwrap_or_default();
    let mut fields = rest.split_whitespace();
    let start_ticks = fields
        .nth(19)
        .and_then(|t| t.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stat has no start time"))?;
    // Field 28 (`startstack`) is index 25 after ')'; we already consumed indices 0..=19, so advance 5 more.
    let startstack = fields.nth(5).and_then(|t| t.parse().ok());
    Ok(ProcIdentity {
        start_ticks,
        startstack,
        comm,
    })
}

/// The process's start time in clock ticks since boot (/proc/<pid>/stat field 22, counted after the command's closing
/// parenthesis, which may itself hold spaces).
#[cfg(all(target_os = "linux", test))]
fn started(proc_dir: &str) -> io::Result<u64> {
    proc_identity(proc_dir).map(|id| id.start_ticks)
}

fn named(e: &io::Error) -> Unreadable {
    Unreadable(match e.kind() {
        io::ErrorKind::NotFound => "FileNotFoundError",
        io::ErrorKind::PermissionDenied => "PermissionError",
        io::ErrorKind::InvalidData => "ProcessLookupError",
        _ => "OSError",
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snapshot(env: &[u8], cwd: &str) -> Caller {
        Caller {
            env: environ(env),
            cwd: cwd.to_owned(),
        }
    }

    #[test]
    fn fleet_home_presence_and_peer_path_resolution() {
        let cases: &[(&[u8], &str)] = &[
            (b"HOME=/mock/user", "/mock/user/.fleet"),
            (
                b"HOME=/mock/user\0FLEET_HOME=\0MELD_HOME=/other",
                "/mock/user/.fleet",
            ),
            (b"MELD_HOME=/mock/legacy", "/mock/legacy"),
            (b"FLEET_HOME=/mock/new\0MELD_HOME=/mock/legacy", "/mock/new"),
            (b"HOME=\0FLEET_HOME=", "/.fleet"),
            (
                b"HOME=/mock/user/\0FLEET_HOME=~/elsewhere",
                "/mock/user/elsewhere",
            ),
            (b"FLEET_HOME=../alias/../resident//", "/mock/resident"),
            (b"FLEET_HOME=/mock/sub/../resident/", "/mock/resident"),
        ];
        for (env, expected) in cases {
            let caller = snapshot(env, "/mock/work");
            let home = Path::new(expected);
            assert_eq!(caller.fleet_home(42).as_deref(), Some(home));
            assert!(caller.is_under(home, 42));
        }
    }

    #[test]
    fn aliases_match_but_other_roots_and_unresolved_paths_do_not() {
        let resident = Path::new("/mock/resident");
        let realpath = |path: &Path| match path.to_str()? {
            "/mock/alias" | "/mock/resident" => Some("/mock/physical".into()),
            "/mock/resident/child" => Some("/mock/physical/child".into()),
            _ => None,
        };
        for (env, matches) in [
            (b"FLEET_HOME=alias".as_slice(), true),
            (b"FLEET_HOME=/mock/resident/child".as_slice(), false),
            (b"FLEET_HOME=/mock/unresolved".as_slice(), false),
        ] {
            let asked = snapshot(env, "/mock").fleet_home(42).unwrap();
            assert_eq!(same_home(&asked, resident, realpath), matches);
        }
        let unavailable = |_: &Path| None;
        assert!(!same_home(Path::new("/a"), Path::new("/b"), unavailable));
        assert!(same_home(Path::new("/a"), Path::new("/a"), unavailable));
    }

    #[test]
    fn unprovable_snapshot_paths_do_not_match() {
        let resident = Path::new("/mock/estate");
        assert!(!snapshot(b"FLEET_HOME=estate", "relative").is_under(resident, 42));
        let ambiguous = Path::new("/mock/estate\u{fffd}");
        assert!(!snapshot(b"FLEET_HOME=/mock/estate\xff", "/mock").is_under(ambiguous, 42));
    }

    #[test]
    fn account_home_uses_peer_uid_or_named_user_and_keeps_unknown_tildes() {
        let by_uid = snapshot(b"", "/mock/work").fleet_home_with(42, |account| {
            assert!(matches!(account, Account::Uid(42)));
            Ok(Some("/mock/account/".into()))
        });
        assert_eq!(by_uid.as_deref(), Some(Path::new("/mock/account/.fleet")));

        let named = snapshot(b"HOME=/override\0FLEET_HOME=~seat/estate", "/mock/work");
        let by_name = named.fleet_home_with(42, |account| {
            assert!(matches!(account, Account::Name("seat")));
            Ok(Some("/mock/named/".into()))
        });
        assert_eq!(by_name.as_deref(), Some(Path::new("/mock/named/estate")));
        let unknown = named.fleet_home_with(42, |_| Ok(None));
        assert_eq!(
            unknown.as_deref(),
            Some(Path::new("/mock/work/~seat/estate"))
        );
        assert!(named
            .fleet_home_with(42, |_| Err(io::ErrorKind::PermissionDenied.into()))
            .is_none());
    }

    #[test]
    fn this_process_reads_as_itself() {
        let me = read(std::process::id() as i32).unwrap();
        assert_eq!(
            me.cwd,
            std::env::current_dir().unwrap().to_string_lossy(),
            "cwd by /proc"
        );
        let path = std::env::var("PATH").unwrap_or_default();
        assert_eq!(
            me.env.get("PATH").and_then(Value::as_str),
            Some(path.as_str())
        );
    }

    #[test]
    fn a_pid_with_no_process_is_unreadable() {
        assert_eq!(read(0).unwrap_err(), Unreadable("ProcessLookupError"));
        // pid_max is at most 2^22 on Linux: this pid never names a process.
        assert_eq!(read(i32::MAX).unwrap_err(), Unreadable("FileNotFoundError"));
    }

    #[test]
    fn env_of_keeps_only_admitted_names_of_a_same_uid_peer() {
        let me = std::process::id() as i32;
        let uid = fleetd_infra::peer::effective_uid();
        let env = env_of(me, uid, |n| n == "PATH").expect("this process reads as itself");
        let path = std::env::var("PATH").unwrap_or_default();
        assert_eq!(env.get("PATH").and_then(Value::as_str), Some(path.as_str()));
        assert_eq!(env.len(), 1, "a name the filter does not admit is passed: {:?}", env.keys());
        assert_eq!(env_of(me, uid, |_| false), Some(Map::new()));
    }

    #[test]
    fn env_of_another_uid_or_no_process_is_none() {
        // The uid gate on the real read: this process, asked for as any other uid, carries no env. The test node has no
        // second account to spawn a peer under, so this is the gate's tooth, not a cross-uid process.
        let me = std::process::id() as i32;
        let uid = fleetd_infra::peer::effective_uid();
        assert!(env_of(me, uid.wrapping_add(1), |_| true).is_none());
        assert!(env_of(me, 0u32.wrapping_sub(1), |_| true).is_none());
        assert!(env_of(0, uid, |_| true).is_none());
        assert!(env_of(i32::MAX, uid, |_| true).is_none());
        let status = "Name:\tx\nUid:\t1000\t1001\t1000\t1001\nGid:\t5\t5\t5\t5\n";
        assert_eq!(effective_uid(status), Some(1001));
        assert_eq!(effective_uid("Name:\tx\n"), None);
    }

    #[test]
    fn environ_rows_split_on_nul_and_the_first_equals() {
        let env = environ(b"A=1\0B=x=y\0junk\0\0C=");
        assert_eq!(env.get("A").and_then(Value::as_str), Some("1"));
        assert_eq!(env.get("B").and_then(Value::as_str), Some("x=y"));
        assert_eq!(env.get("C").and_then(Value::as_str), Some(""));
        assert_eq!(env.len(), 3);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn started_refuses_symlinked_proc_stat() {
        let base = std::env::temp_dir().join(format!("g5-caller-stat-link-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let real_dir = base.join("real");
        let link_dir = base.join("linked");
        std::fs::create_dir_all(&real_dir).unwrap();
        std::fs::create_dir_all(&link_dir).unwrap();
        let outside = base.join("outside-stat");
        // 22 fields: pid (comm) state + 19 whitespace fields; field index 19 after ')' is starttime (999).
        std::fs::write(&outside, "123 (cmd) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 999 20\n").unwrap();
        std::fs::copy(&outside, real_dir.join("stat")).unwrap();
        assert_eq!(started(real_dir.to_str().unwrap()).unwrap(), 999);

        std::os::unix::fs::symlink(&outside, link_dir.join("stat")).unwrap();
        let err = started(link_dir.to_str().unwrap());
        assert!(err.is_err(), "started() must refuse a symlinked /proc/<pid>/stat: {err:?}");

        // Also prove read_proc_dir refuses a symlinked /proc/<pid>/environ.
        let env_dir = base.join("env-linked");
        std::fs::create_dir_all(&env_dir).unwrap();
        std::fs::copy(&outside, env_dir.join("stat")).unwrap();
        let outside_env = base.join("outside-environ");
        std::fs::write(&outside_env, b"SECRET=1\0").unwrap();
        std::os::unix::fs::symlink(&outside_env, env_dir.join("environ")).unwrap();
        std::os::unix::fs::symlink(&base, env_dir.join("cwd")).unwrap();
        let env_err = read_proc_dir(env_dir.to_str().unwrap());
        let _ = std::fs::remove_dir_all(&base);
        assert_eq!(env_err.err(), Some(Unreadable("OSError")), "read_proc_dir must refuse symlinked environ");
    }

    #[cfg(target_os = "linux")]
    fn thread_rchar() -> u64 {
        let text = std::fs::read_to_string("/proc/thread-self/io").expect("read /proc/thread-self/io");
        text.lines()
            .find_map(|l| l.strip_prefix("rchar:")?.trim().parse::<u64>().ok())
            .expect("rchar in /proc/thread-self/io")
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn wave9_proc_environ_cache_cuts_warm_rchar_and_invalidates_on_pid_reuse_exec_and_cwd() {
        let base = std::env::temp_dir().join(format!("g5-caller-cache-w9-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let proc_dir = base.join("proc_4242");
        let cwd_a = base.join("cwd_a");
        let cwd_b = base.join("cwd_b");
        std::fs::create_dir_all(&proc_dir).unwrap();
        std::fs::create_dir_all(&cwd_a).unwrap();
        std::fs::create_dir_all(&cwd_b).unwrap();

        let make_stat = |comm: &str, start_ticks: u64, startstack: u64| {
            // Fields after ')': 3..=21 (19 fields), 22=start_ticks, 23..=27 (5 fields), 28=startstack.
            format!(
                "4242 ({comm}) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 {start_ticks} 100 200 300 400 500 {startstack} 0\n"
            )
        };
        let mut big_env = b"FLEET_CHAT_NAME=seat-alpha\0HOME=/mock/alpha\0".to_vec();
        for i in 0..480usize {
            big_env.extend_from_slice(format!("PAD_{i:04}={}\0", "x".repeat(90)).as_bytes());
        }
        assert!(big_env.len() > 45_000, "test environ must mimic ~46KB agent environ");

        std::fs::write(proc_dir.join("stat"), make_stat("agent", 10001, 0x7fff_1000)).unwrap();
        std::fs::write(proc_dir.join("environ"), &big_env).unwrap();
        std::os::unix::fs::symlink(&cwd_a, proc_dir.join("cwd")).unwrap();

        let pstr = proc_dir.to_str().unwrap();
        let cold = read_proc_dir(pstr).expect("cold read");
        assert_eq!(cold.env.get("FLEET_CHAT_NAME").and_then(Value::as_str), Some("seat-alpha"));
        assert_eq!(cold.cwd, cwd_a.to_string_lossy());

        // 20 warm calls on unchanged (pid, start_ticks, startstack): environ must NOT be re-read (~1x stat only).
        let r0 = thread_rchar();
        for _ in 0..20 {
            let got = read_proc_dir(pstr).expect("warm read");
            assert_eq!(got.env.get("FLEET_CHAT_NAME").and_then(Value::as_str), Some("seat-alpha"));
            assert_eq!(got.cwd, cwd_a.to_string_lossy());
        }
        let warm_bytes = thread_rchar().saturating_sub(r0);
        assert!(
            warm_bytes < (big_env.len() as u64) * 2,
            "20 warm read_proc_dir calls must not re-read 48KB environ each time (read {warm_bytes} B, env={} B)",
            big_env.len()
        );

        // Changing cwd must take effect immediately without caching cwd.
        std::fs::remove_file(proc_dir.join("cwd")).unwrap();
        std::os::unix::fs::symlink(&cwd_b, proc_dir.join("cwd")).unwrap();
        let moved = read_proc_dir(pstr).expect("cwd moved");
        assert_eq!(moved.cwd, cwd_b.to_string_lossy(), "cwd must never be cached");
        assert_eq!(moved.env.get("FLEET_CHAT_NAME").and_then(Value::as_str), Some("seat-alpha"));

        // PID reuse (start_ticks changed) must immediately invalidate and read fresh environ.
        std::fs::write(proc_dir.join("stat"), make_stat("agent", 20002, 0x7fff_1000)).unwrap();
        std::fs::write(proc_dir.join("environ"), b"FLEET_CHAT_NAME=seat-beta\0").unwrap();
        let reused = read_proc_dir(pstr).expect("pid reused");
        assert_eq!(
            reused.env.get("FLEET_CHAT_NAME").and_then(Value::as_str),
            Some("seat-beta"),
            "changed start_ticks must invalidate cached environ immediately"
        );

        // In-place execve (same start_ticks, new startstack) must immediately invalidate.
        std::fs::write(proc_dir.join("stat"), make_stat("agent", 20002, 0x7fff_9999)).unwrap();
        std::fs::write(proc_dir.join("environ"), b"FLEET_CHAT_NAME=seat-gamma\0").unwrap();
        let execed = read_proc_dir(pstr).expect("execve changed startstack");
        assert_eq!(
            execed.env.get("FLEET_CHAT_NAME").and_then(Value::as_str),
            Some("seat-gamma"),
            "changed startstack must invalidate cached environ immediately"
        );

        // Cache must report live entries and finite bounds through proc_environ_cache_reading().
        let entry = crate::census_row::of("front.caller.proc_environ", || vec![proc_environ_cache_reading()]);
        assert_eq!(entry.source_field, "caller.rs:ProcEnvironCache::entries");
        assert!(entry.entries >= 1 && entry.bytes.is_some_and(|b| b > 0), "expected live entry: {entry:?}");
        assert!(entry.bound.is_some() && entry.bound_bytes.is_some(), "cache must report finite bounds: {entry:?}");

        let _ = std::fs::remove_dir_all(&base);
    }

    /// danger: stuck: front.caller.proc_environ hit 99.8% of its 16 MiB byte cap at 621/1024 entries on live hub, thrashing /proc/<pid>/environ re-reads
    #[cfg(target_os = "linux")]
    #[test]
    fn proc_environ_cache_holds_700_active_callers_without_byte_cap_thrashing() {
        let base = std::env::temp_dir().join(format!(
            "fleet-caller-cap-thrash-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cwd = base.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();

        let mut env_bytes = b"FLEET_CHAT_NAME=seat-cap\0HOME=/mock/cap\0".to_vec();
        // ~27 KiB HeapSize per entry (matching live heap_census: 16.75 MB / 621 entries), so 700
        // entries (~19 MiB) overflow the old 16 MiB cap while leaving ample headroom under 32 MiB
        // in a cache of this test's own: the process-wide one also holds what other tests read meanwhile.
        for i in 0..120usize {
            env_bytes.extend_from_slice(format!("ENV_KEY_{i:03}={}\0", "v".repeat(65)).as_bytes());
        }
        let mut dirs = Vec::with_capacity(700);
        for idx in 0..700u64 {
            dirs.push(write_synthetic_proc_dir(&base, &format!("proc_{idx}"), 50_000 + idx, &cwd, &env_bytes));
        }

        let cache = Mutex::new(ProcEnvironCache::default());
        // Cold pass loads 700 distinct callers (~18-20 MiB heap accounted, matching live 621-entry saturation).
        for p in &dirs {
            let c = read_proc_dir_through(&cache, p).expect("cold read");
            assert_eq!(c.env.get("FLEET_CHAT_NAME").and_then(Value::as_str), Some("seat-cap"));
        }

        // Warm pass over all 700 callers must hit cache without byte-cap eviction (~700 x ~100 B stat only).
        let r0 = thread_rchar();
        for p in &dirs {
            let c = read_proc_dir_through(&cache, p).expect("warm read");
            assert_eq!(c.env.get("FLEET_CHAT_NAME").and_then(Value::as_str), Some("seat-cap"));
        }
        let warm_rchar = thread_rchar().saturating_sub(r0);
        eprintln!("[METRIC proc_environ_700_warm] warm_rchar={warm_rchar}");
        assert!(
            warm_rchar < 512 * 1024,
            "700 warm read_proc_dir calls read {warm_rchar} B (expected < 512 KiB; byte-cap thrash re-reads ~16+ KiB environ per evicted caller)"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(target_os = "linux")]
    fn write_synthetic_proc_dir(base: &Path, name: &str, pid: u64, cwd: &Path, env_bytes: &[u8]) -> String {
        let pdir = base.join(name);
        std::fs::create_dir_all(&pdir).unwrap();
        let stat = format!(
            "{pid} (agent) S 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 {} 100 200 300 400 500 {} 0\n",
            10_000 + pid,
            0x7fff_0000u64 + pid * 16
        );
        std::fs::write(pdir.join("stat"), stat).unwrap();
        std::fs::write(pdir.join("environ"), env_bytes).unwrap();
        std::os::unix::fs::symlink(cwd, pdir.join("cwd")).unwrap();
        pdir.to_string_lossy().into_owned()
    }

    // danger: stuck: dead ephemeral hook PIDs fill front.caller.proc_environ to 32 MiB/32 MiB and evict active long-lived callers
    #[cfg(target_os = "linux")]
    #[test]
    fn dead_proc_entries_are_reaped_before_evicting_live_callers() {
        let base = std::env::temp_dir().join(format!(
            "fleetd-front-caller-reap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let cwd = base.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();

        let mut big_env = b"FLEET_CHAT_NAME=live-seat\0HOME=/mock/live\0".to_vec();
        big_env.extend(std::iter::repeat_n(b'x', 64 * 1024));
        let live_dir = write_synthetic_proc_dir(&base, "live_0", 1000, &cwd, &big_env);

        let cache = Mutex::new(ProcEnvironCache::default());
        // Insert live caller first (oldest tick = 1).
        let _ = read_proc_dir_through(&cache, &live_dir).expect("cold live");

        // Fill cache past its 32 MiB byte cap with 600 ephemeral callers (~64 KiB each = ~38 MiB) that then exit (dir removed).
        for idx in 1..=600u64 {
            let d = write_synthetic_proc_dir(&base, &format!("dead_{idx}"), 1000 + idx, &cwd, &big_env);
            let _ = read_proc_dir_through(&cache, &d).expect("cold dead");
            std::fs::remove_dir_all(&d).unwrap();
        }

        // The live caller MUST still be warm in cache (dead entries reaped before evicting live_0), reading only ~stat (< 4 KiB), not 64 KiB environ.
        let r0 = thread_rchar();
        let c = read_proc_dir_through(&cache, &live_dir).expect("warm live");
        let warm_rchar = thread_rchar().saturating_sub(r0);
        assert_eq!(c.env.get("FLEET_CHAT_NAME").and_then(Value::as_str), Some("live-seat"));
        assert!(
            warm_rchar < 4096,
            "live caller was evicted by dead ephemeral PIDs and re-read {warm_rchar} B (expected < 4 KiB)"
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    // danger: stuck: keyless settings.cli_read previously read the full ~10 KiB /proc/<pid>/environ and polluted PROC_ENVIRON_CACHE just to prove same-uid
    #[cfg(target_os = "linux")]
    #[test]
    fn same_uid_alive_proves_peer_with_one_environ_byte_and_zero_cache_pollution() {
        let base = std::env::temp_dir().join(format!(
            "fleetd-front-caller-uid-{}-{}",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let cwd = base.join("cwd");
        std::fs::create_dir_all(&cwd).unwrap();

        let mut big_env = b"A=1\0".to_vec();
        big_env.extend(std::iter::repeat_n(b'z', 64 * 1024));
        let pdir = write_synthetic_proc_dir(&base, "peer_1", 2001, &cwd, &big_env);
        std::fs::write(Path::new(&pdir).join("status"), "Name:\tpeer\nUid:\t1000\t1000\t1000\t1000\n").unwrap();

        let r0 = thread_rchar();
        assert!(same_uid_alive_in(&pdir, 1000), "matching euid with non-empty environ must pass");
        let rchar = thread_rchar().saturating_sub(r0);
        assert!(rchar < 4096, "same_uid_alive_in must not read full 64 KiB environ, read {rchar} B");
        assert!(!same_uid_alive_in(&pdir, 1001), "mismatched euid must fail closed");

        // Empty environ (exec window) fails closed just like env_of.
        std::fs::write(Path::new(&pdir).join("environ"), b"").unwrap();
        assert!(!same_uid_alive_in(&pdir, 1000), "empty environ must fail closed");

        let _ = std::fs::remove_dir_all(&base);
    }
}
