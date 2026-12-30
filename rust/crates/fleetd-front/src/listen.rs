
pub use fleetd_infra::accept::{bind, identity, unlink_own, via_dir, SUN_PATH_BYTES};

use std::fs::{self, DirBuilder};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Component, Path, PathBuf};

/// The socket beneath the state root, as every client derives it (client/PROTOCOL.md Transport: `<root>/run/fleetd.sock`;
/// the state root is the socket's grandparent). The protocol's name, so not a setting.
pub const SOCKET_REL: [&str; 2] = ["run", "fleetd.sock"];

/// The first descriptor a service manager passes (sd_listen_fds' SD_LISTEN_FDS_START).
const LISTEN_FDS_START: i32 = 3;

/// The runtime subtree beneath a fleet home that the front's state root lives in.
pub const DEFAULT_ROOT_DIR: &str = "fleetd-front";

/// The state root from the environment, in the routed client's order: `FLEETD_STATE_ROOT` names it outright; else `$FLEET_HOME` (then `$MELD_HOME`) names the fleet home and the root is `<home>/_global/fleetd-front`; else `~/.fleet/_global/fleetd-front`.
pub fn state_root_from_env() -> Result<PathBuf, String> {
    roots(env_var).map(|(state, _)| state)
}

pub fn global_dir_from_env() -> Result<PathBuf, String> {
    roots(env_var).map(|(_, global)| global)
}

/// The global directory from a caller's own environment lookup (a Host's env), by the same rules.
pub(crate) fn global_dir_with(var: impl Fn(&str) -> Option<PathBuf>) -> Result<PathBuf, String> {
    roots(var).map(|(_, global)| global)
}

fn env_var(name: &str) -> Option<PathBuf> {
    std::env::var_os(name).map(PathBuf::from)
}

fn non_empty(path: Option<PathBuf>) -> Option<PathBuf> {
    path.filter(|p| !p.as_os_str().is_empty())
}

/// (state root, global dir) from an environment lookup.
fn roots(var: impl Fn(&str) -> Option<PathBuf>) -> Result<(PathBuf, PathBuf), String> {
    let (root, global) = if let Some(root) = non_empty(var("FLEETD_STATE_ROOT")) {
        (root.clone(), root)
    } else if let Some(home) = non_empty(var("FLEET_HOME").or_else(|| var("MELD_HOME"))) {
        let global = home.join("_global");
        (global.join(DEFAULT_ROOT_DIR), global)
    } else if let Some(home) = non_empty(var("HOME")) {
        let global = home.join(".fleet").join("_global");
        (global.join(DEFAULT_ROOT_DIR), global)
    } else {
        return Err("no state root: set FLEETD_STATE_ROOT or FLEET_HOME".into());
    };
    if !root.is_absolute() || root.components().any(|c| c == Component::ParentDir) {
        return Err(format!(
            "state root {} must be an absolute path with no ..",
            root.display()
        ));
    }
    Ok((root, global))
}

/// A routed global directory names the estate, even when the front's state path was set explicitly. Staging can use
/// the service directory as its global directory as well. An arbitrary explicit root names no estate by itself.
pub(crate) fn home_from_global(global: &Path) -> Option<&Path> {
    let ancestor = if global.file_name()? == DEFAULT_ROOT_DIR {
        global.parent()?
    } else {
        global
    };
    if ancestor.file_name()? == "_global" {
        ancestor.parent()
    } else {
        None
    }
}

pub fn check_private(dir: &Path) -> Result<(), String> {
    let meta = fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let uid = fleetd_infra::peer::effective_uid();
    if !meta.is_dir() || meta.uid() != uid || meta.mode() & 0o077 != 0 {
        return Err(format!(
            "{} must be a directory owned by uid {uid} with mode 0700",
            dir.display()
        ));
    }
    if fs::canonicalize(dir).map_err(|e| format!("{}: {e}", dir.display()))? != dir {
        return Err(format!("{} has a symlink on its path", dir.display()));
    }
    Ok(())
}

pub const SHARED_STATE_DIRS: [&str; 3] = [".state/seat-rest", ".state/freeze", ".state/beacons"];

pub fn lay_shared_state(global: &Path, state_root: &Path) -> Vec<String> {
    let mut split = Vec::new();
    if global == state_root {
        return split;
    }
    for rel in SHARED_STATE_DIRS {
        let (target, link) = (global.join(rel), state_root.join(rel));
        let made = DirBuilder::new().recursive(true).mode(0o700).create(&target);
        let parent = link.parent().map(|p| DirBuilder::new().recursive(true).mode(0o700).create(p));
        let laid = match (made, parent, fs::symlink_metadata(&link)) {
            (Err(e), _, _) => Err(format!("{}: {e}", target.display())),
            (_, Some(Err(e)), _) => Err(format!("{}: {e}", link.display())),
            (_, _, Ok(meta)) if meta.file_type().is_symlink() => match fs::read_link(&link) {
                Ok(to) if to == target || fs::canonicalize(&link).ok() == fs::canonicalize(&target).ok() => Ok(()),
                Ok(to) => Err(format!("{} links to {}, not {}: left as it is", link.display(), to.display(), target.display())),
                Err(e) => Err(format!("{}: {e}", link.display())),
            },
            (_, _, Ok(_)) => Err(format!("{} is not a link to {}: its records stay beneath the state root", link.display(), target.display())),
            (_, _, Err(e)) if e.kind() == io::ErrorKind::NotFound => {
                std::os::unix::fs::symlink(&target, &link).map_err(|e| format!("{}: {e}", link.display()))
            }
            (_, _, Err(e)) => Err(format!("{}: {e}", link.display())),
        };
        if let Err(why) = laid {
            split.push(why);
        }
    }
    split
}

pub fn lay_private_chat(global: &Path, state_root: &Path) -> Vec<String> {
    let mut notes = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut targets = vec![global.join("chat")];
    let link = state_root.join("chat");
    if fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
        if let Ok(to) = fs::read_link(&link) {
            targets.push(if to.is_absolute() { to } else { state_root.join(to) });
        }
    } else if state_root != global {
        targets.push(link);
    }
    let me = fleetd_infra::peer::effective_uid();
    for dir in targets {
        let key = fs::canonicalize(&dir).unwrap_or_else(|_| dir.clone());
        if seen.contains(&key) {
            continue;
        }
        seen.push(key);
        match fs::symlink_metadata(&dir) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                if let Err(e) = DirBuilder::new().recursive(true).mode(0o700).create(&dir) {
                    notes.push(format!("{}: {e}", dir.display()));
                }
            }
            Err(e) => notes.push(format!("{}: {e}", dir.display())),
            Ok(m) if !m.is_dir() => notes.push(format!("{} is not a directory: left as it is", dir.display())),
            Ok(m) if m.uid() != me => notes.push(format!("{} belongs to uid {}: left as it is", dir.display(), m.uid())),
            Ok(m) if m.mode() & 0o077 != 0 => {
                use std::os::unix::fs::PermissionsExt;
                let was = m.mode() & 0o777;
                match fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)) {
                    Ok(()) => notes.push(format!("{} was {was:04o}: made private (0700)", dir.display())),
                    Err(e) => notes.push(format!("{} is {was:04o} and would not be made private: {e}", dir.display())),
                }
            }
            Ok(_) => {}
        }
    }
    notes
}

pub const ALIAS_LINKS: [&str; 2] = ["fleetd-seat.sock", "fleetd-seat-pilot.sock"];

/// The socket path beneath a checked state root, its `run/` made private if absent and the seat socket aliases laid
/// (create-only, never retargeting one that is already there).
pub fn prepare(state_root: &Path) -> Result<PathBuf, String> {
    check_private(state_root)?;
    let run = state_root.join(SOCKET_REL[0]);
    match DirBuilder::new().mode(0o700).create(&run) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(format!("{}: {e}", run.display())),
    }
    check_private(&run)?;
    for name in ALIAS_LINKS {
        let alias = run.join(name);
        if alias.symlink_metadata().is_err() {
            let _ = std::os::unix::fs::symlink(SOCKET_REL[1], &alias);
        }
    }
    Ok(run.join(SOCKET_REL[1]))
}

/// A listener the service manager passed for exactly this path, or None when none was passed. The activation words are
/// taken out of the environment either way, so nothing this process starts inherits them.
#[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
pub fn inherited(socket: &Path) -> Result<Option<UnixListener>, String> {
    let pid = std::env::var("LISTEN_PID").ok();
    let fds = std::env::var("LISTEN_FDS").ok();
    for word in ["LISTEN_PID", "LISTEN_FDS", "LISTEN_FDNAMES"] {
        std::env::remove_var(word);
    }
    match (pid, fds) {
        (Some(pid), Some(fds)) if pid.trim() == std::process::id().to_string() => {
            if fds.trim() != "1" {
                return Err(format!(
                    "socket activation passed {fds} descriptors; fleetd takes one, its socket"
                ));
            }
            let listener = adopt_listen_fd();
            let named = listener
                .local_addr()
                .map_err(|e| format!("activation socket: {e}"))?;
            if named.as_pathname() != Some(socket) {
                return Err(format!(
                    "socket activation passed {named:?}, not a socket at {}",
                    socket.display()
                ));
            }
            Ok(Some(listener))
        }
        _ => Ok(None),
    }
}

/// Whether the service manager passed this process its socket (LISTEN_PID names this process and LISTEN_FDS is set),
/// read without taking the words out: `inherited` takes them when it adopts the socket.
pub fn activated() -> bool {
    std::env::var("LISTEN_PID").is_ok_and(|pid| pid.trim() == std::process::id().to_string())
        && std::env::var_os("LISTEN_FDS").is_some()
}

/// The environment word naming the switcher's accept gate: the path of a Unix stream socket the switcher listens on
/// while it hands the held socket from the front serving it to this one (go/staging/handover.go `handover`). Unset, the
/// front starts as it always has.
pub const ACCEPT_GATE_ENV: &str = "FLEETD_ACCEPT_GATE";

/// The word a gated front reads on its gate before it takes a dial: anything else, or the gate closing, ends its start.
pub const GATE_GO: &str = "go";

/// The longest line a gate is read for: "go" and its newline, with room; a gate that says more is not a switcher.
const GATE_LINE_MAX: u64 = 64;

/// The switcher's accept gate this start is held at, taken out of the environment (as the activation words are) so
/// nothing this process starts inherits it. A gate holds a front back from a socket another front still serves, so it is
/// only ever given beside a passed socket; `start` refuses one that comes alone.
#[allow(clippy::disallowed_methods, reason = "the front's own start words (activation, handover gate and release), taken out of its environment at start so no child it starts inherits them")]
pub fn accept_gate() -> Option<PathBuf> {
    let gate = std::env::var_os(ACCEPT_GATE_ENV).filter(|v| !v.is_empty());
    std::env::remove_var(ACCEPT_GATE_ENV);
    gate.map(PathBuf::from)
}

/// Set once this start read `go` at its gate: from then on it alone holds the socket, and a start that fails must hand
/// the socket on (handover::Fallback) rather than leave it with no front.
static GATE_OPENED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether this start's gate said `go`.
pub fn gate_opened() -> bool {
    GATE_OPENED.load(std::sync::atomic::Ordering::SeqCst)
}

/// What the serving front says to a next front that armed `store`: it let the identity store go and still serves.
pub const GATE_STORE: &str = "store";

/// What that next front answers once it holds the store and answered its own calls: it can take the socket.
pub const GATE_SERVES: &str = "serves";

/// This start's side of its gate. It dials it and says `armed <pid>` once everything a start builds is built (`armed <pid>
/// store` when it wants the store before the socket), then reads one word at a time. `go` opens the gate: the switcher
/// has stopped the front that was serving (it closed its listener), so this one may take the dials queued on the held
/// socket and say its phase. Any other word, or the gate closing, refuses the start: the switcher gave up the handover, and
/// the front that was serving serves on. No deadline of its own: the switcher bounds the wait, and closing the gate ends it.
pub struct Gate {
    conn: BufReader<UnixStream>,
    path: PathBuf,
}

impl Gate {
    pub fn arm(path: &Path, store_first: bool) -> Result<Gate, String> {
        let conn = via_dir(path, |p| UnixStream::connect(p)).map_err(|e| format!("{ACCEPT_GATE_ENV} {}: {e}", path.display()))?;
        let mut gate = Gate { conn: BufReader::new(conn), path: path.to_path_buf() };
        let word = if store_first { format!(" {GATE_STORE}") } else { String::new() };
        gate.say(&format!("armed {}{word}", std::process::id()))?;
        Ok(gate)
    }

    pub fn say(&mut self, word: &str) -> Result<(), String> {
        writeln!(self.conn.get_mut(), "{word}").map_err(|e| format!("{ACCEPT_GATE_ENV} {}: {e}", self.path.display()))
    }

    /// Read the next word, which must be `want`.
    pub fn expect(&mut self, want: &str) -> Result<(), String> {
        let mut line = String::new();
        let path = self.path.display();
        (&mut self.conn).take(GATE_LINE_MAX).read_line(&mut line).map_err(|e| format!("{ACCEPT_GATE_ENV} {path}: {e}"))?;
        match line.trim_end_matches('\n') {
            said if said == want => {
                if want == GATE_GO {
                    GATE_OPENED.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                Ok(())
            }
            "" => Err(format!("the accept gate {path} closed before it said {want}: the switcher gave up the handover; not serving")),
            said => Err(format!("the accept gate {path} said {said:?}, not {want}: not serving")),
        }
    }
}

/// The descriptor the service manager passed. sd_listen_fds' contract: when LISTEN_PID is this process and LISTEN_FDS
/// is 1, descriptor 3 is an open listening socket handed to this process alone, and nothing else in it owns that number.
#[allow(unsafe_code)]
fn adopt_listen_fd() -> UnixListener {
    use std::os::unix::io::FromRawFd;
    // SAFETY: the contract above; `inherited` calls this once, after checking LISTEN_PID and LISTEN_FDS.
    unsafe { UnixListener::from_raw_fd(LISTEN_FDS_START) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixStream;

    #[test]
    fn the_chat_store_is_laid_private_and_a_looser_own_dir_is_tightened() {
        let base = std::env::temp_dir().join(format!("lay-chat-private-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let global = base.join("_global");
        let root = global.join("fleetd-front");
        let rooms = base.join("rooms");
        fs::create_dir_all(global.join("chat")).unwrap();
        fs::set_permissions(global.join("chat"), fs::Permissions::from_mode(0o775)).unwrap();
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(&rooms, root.join("chat")).unwrap();
        let notes = lay_private_chat(&global, &root);
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&global.join("chat")), 0o700, "{notes:?}");
        assert_eq!(mode(&rooms), 0o700, "the rooms a dangling chat link names are made private: {notes:?}");
        assert!(notes.iter().any(|n| n.contains("0775") && n.contains("0700")), "a tightened dir is named: {notes:?}");
        fs::set_permissions(&rooms, fs::Permissions::from_mode(0o755)).unwrap();
        lay_private_chat(&global, &root);
        assert_eq!(mode(&rooms), 0o700, "rooms remade 0755 are tightened");
        assert!(lay_private_chat(&global, &root).is_empty(), "a private store is left alone and says nothing");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_fresh_state_root_links_the_shared_state_and_a_real_dir_is_named_never_moved() {
        let base = std::env::temp_dir().join(format!("g5-lay-shared-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let global = base.join("_global");
        let root = global.join("fleetd-front");
        fs::create_dir_all(&root).unwrap();
        assert_eq!(lay_shared_state(&global, &root), Vec::<String>::new());
        for rel in SHARED_STATE_DIRS {
            assert_eq!(fs::read_link(root.join(rel)).unwrap(), global.join(rel), "{rel}");
            assert!(global.join(rel).is_dir(), "{rel}");
        }
        fs::write(root.join(".state/beacons/alice.7.json"), b"{}").unwrap();
        assert!(global.join(".state/beacons/alice.7.json").is_file(), "a row the state root writes is the global's");
        assert_eq!(lay_shared_state(&global, &root), Vec::<String>::new(), "a second lay changes nothing");

        let other = base.join("other");
        fs::create_dir_all(other.join(".state/beacons")).unwrap();
        fs::write(other.join(".state/beacons/kept.json"), b"{}").unwrap();
        let split = lay_shared_state(&global, &other);
        assert_eq!(split.len(), 1, "{split:?}");
        assert!(split[0].contains("beacons") && split[0].contains("is not a link"), "{split:?}");
        assert!(other.join(".state/beacons/kept.json").is_file(), "never moved or removed");
        assert!(lay_shared_state(&global, &global).is_empty(), "a state root that is the global links nothing");

        let elsewhere = base.join("elsewhere");
        let wrong = base.join("wrong");
        fs::create_dir_all(elsewhere.join(".state")).unwrap();
        fs::create_dir_all(&wrong).unwrap();
        std::os::unix::fs::symlink(&wrong, elsewhere.join(".state/freeze")).unwrap();
        let split = lay_shared_state(&global, &elsewhere);
        assert_eq!(split.len(), 1, "{split:?}");
        assert!(split[0].contains("freeze") && split[0].contains("left as it is"), "{split:?}");
        assert_eq!(fs::read_link(elsewhere.join(".state/freeze")).unwrap(), wrong, "a link elsewhere is never relinked");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_duties_read_the_global_dir_the_routed_state_root_sits_in() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| PathBuf::from(v))
            }
        };
        let (state, global) = roots(env(&[("FLEET_HOME", "/h")])).unwrap();
        assert_eq!(state, Path::new("/h/_global/fleetd-front"));
        assert_eq!(
            global,
            Path::new("/h/_global"),
            "registry.json and premises/ live here"
        );
        let (state, global) = roots(env(&[("HOME", "/u"), ("FLEETD_STATE_ROOT", "/s")])).unwrap();
        assert_eq!(
            (state.as_path(), global.as_path()),
            (Path::new("/s"), Path::new("/s"))
        );
        assert!(roots(env(&[("FLEETD_STATE_ROOT", "rel")])).is_err());
        let (state, global) =
            roots(env(&[("HOME", "/u"), ("FLEET_HOME", ""), ("MELD_HOME", "/m")])).unwrap();
        assert_eq!(state, Path::new("/u/.fleet/_global/fleetd-front"));
        assert_eq!(global, Path::new("/u/.fleet/_global"));
    }

    #[test]
    fn the_hook_estate_is_not_the_service_state_directory() {
        for global in ["/fleet/_global", "/fleet/_global/fleetd-front"] {
            assert_eq!(home_from_global(Path::new(global)), Some(Path::new("/fleet")));
        }
        assert_eq!(home_from_global(Path::new("/opaque/state")), None);
        assert_eq!(home_from_global(Path::new("/opaque/fleetd-front")), None);
    }

    fn private_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("{name}{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        fs::canonicalize(dir).unwrap()
    }

    #[test]
    fn a_root_others_can_read_is_refused() {
        let dir = private_dir("g5open");
        assert!(check_private(&dir).is_ok());
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(check_private(&dir).is_err());
        fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_deep_home_still_binds_and_an_abandoned_socket_is_cleared() {
        // Alone: a listener dropped here is not abandoned while a sibling test's spawn holds its fork's copy of the fd
        // table (the copy lives until that child's exec closes it), so the clearing bind read a live socket and refused
        // ("exists and is not an abandoned socket"): 6 of 48 red under 16 loaded copies at 64 test threads, 0 of 48 at
        // one thread, job_db5695aed9a2c51995473687 (11 of 64 in job_cfaa868913bf3fcd5acc224d).
        alone!();
        let dir = private_dir("g5deep");
        let mut deep = dir.clone();
        while deep.as_os_str().len() < SUN_PATH_BYTES + 10 {
            deep = deep.join("a-long-directory-name");
        }
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&deep)
            .unwrap();
        let socket = prepare(&deep).unwrap();
        assert!(socket.as_os_str().len() >= SUN_PATH_BYTES);
        let first = bind(&socket).unwrap();
        assert!(bind(&socket).is_err(), "a live socket is never taken over");
        drop(first);
        let second = bind(&socket).expect("a socket nobody listens on is cleared");
        assert!(
            via_dir(&socket, |p| UnixStream::connect(p)).is_ok(),
            "and the new one answers at the same path"
        );
        drop(second);
        fs::remove_dir_all(&dir).unwrap();
    }

    /// A fresh state root gets the two seat socket aliases beside fleetd.sock, relative to it, so every seat's hook
    /// (the default release.follow.hook_sock names fleetd-seat.sock) reaches the front with no setting typed;
    /// an alias already there (even dangling) is left as it is.
    #[test]
    fn prepare_lays_the_seat_socket_aliases_once_and_never_retargets_one() {
        let base = std::env::temp_dir().join(format!("g5-prepare-alias-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let root = base.join("fleetd-front");
        fs::create_dir_all(&root).unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = prepare(&root).unwrap();
        let run = root.join("run");
        for name in ALIAS_LINKS {
            assert_eq!(fs::read_link(run.join(name)).unwrap(), std::path::PathBuf::from("fleetd.sock"), "{name}");
        }
        assert_eq!(socket, run.join("fleetd.sock"));
        fs::remove_file(run.join("fleetd-seat.sock")).unwrap();
        std::os::unix::fs::symlink("elsewhere.sock", run.join("fleetd-seat.sock")).unwrap();
        let _ = prepare(&root).unwrap();
        assert_eq!(fs::read_link(run.join("fleetd-seat.sock")).unwrap(), std::path::PathBuf::from("elsewhere.sock"), "an existing alias is never retargeted");
        fs::remove_dir_all(&base).unwrap();
    }
}
