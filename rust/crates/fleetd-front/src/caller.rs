
use fleetd_infra::account::{self, Account};
use fleetd_infra::shell::normpath;
use serde_json::{Map, Value};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};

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
        let before = started(&proc_dir).ok()?;
        let status = std::fs::read_to_string(format!("{proc_dir}/status")).ok()?;
        if effective_uid(&status) != Some(uid) {
            return None;
        }
        let raw = std::fs::read(format!("{proc_dir}/environ")).ok()?;
        if raw.is_empty() || started(&proc_dir).ok()? != before {
            return None;
        }
        let mut env = Map::new();
        for row in raw.split(|b| *b == 0) {
            let Some(eq) = row.iter().position(|b| *b == b'=') else {
                continue;
            };
            let name = String::from_utf8_lossy(&row[..eq]);
            if keep(&name) {
                let value = String::from_utf8_lossy(&row[eq + 1..]).into_owned();
                env.insert(name.into_owned(), Value::String(value));
            }
        }
        Some(env)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (uid, keep);
        None
    }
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
    let mut env = Map::new();
    for row in raw.split(|b| *b == 0) {
        if let Some(eq) = row.iter().position(|b| *b == b'=') {
            let name = String::from_utf8_lossy(&row[..eq]).into_owned();
            let value = String::from_utf8_lossy(&row[eq + 1..]).into_owned();
            env.insert(name, Value::String(value));
        }
    }
    env
}

#[cfg(target_os = "linux")]
fn read_proc_dir(proc_dir: &str) -> Result<Caller, Unreadable> {
    let before = started(proc_dir).map_err(|e| named(&e))?;
    let raw = fleetd_infra::fs::read_regular(Path::new(&format!("{proc_dir}/environ")))
        .map_err(|e| named(&e))?;
    let cwd = std::fs::read_link(format!("{proc_dir}/cwd")).map_err(|e| named(&e))?;
    if started(proc_dir).map_err(|e| named(&e))? != before {
        return Err(Unreadable("ProcessLookupError"));
    }
    Ok(Caller {
        env: environ(&raw),
        cwd: cwd.to_string_lossy().into_owned(),
    })
}

/// The process's start time in clock ticks since boot (/proc/<pid>/stat field 22, counted after the command's closing
/// parenthesis, which may itself hold spaces).
#[cfg(target_os = "linux")]
fn started(proc_dir: &str) -> io::Result<u64> {
    let bytes = fleetd_infra::fs::read_regular(Path::new(&format!("{proc_dir}/stat")))?;
    let stat = String::from_utf8(bytes)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    let rest = stat.rsplit_once(')').map(|(_, rest)| rest).unwrap_or("");
    rest.split_whitespace()
        .nth(19)
        .and_then(|t| t.parse().ok())
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "stat has no start time"))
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
}
