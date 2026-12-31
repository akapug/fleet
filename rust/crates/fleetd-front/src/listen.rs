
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

/// Only serve checks the register, once, before even loading settings. Ordinary root lookups (including
/// the ones made by running duties) must not scan seats or change meaning when a record changes.
pub(crate) fn startup_roots() -> Result<(PathBuf, PathBuf), String> {
    checked_roots(env_var, |why| eprintln!("fleetd: start: {why}"))
}

fn checked_roots(var: impl Fn(&str) -> Option<PathBuf>, mut warn: impl FnMut(String)) -> Result<(PathBuf, PathBuf), String> {
    let (root, global) = roots(var)?;
    // Accept an owner's link naming an existing routed estate, not a link below it, nor a redirect
    // for first creation. The usual no-links and private-mode checks still apply to the actual root.
    let linked = global.parent().filter(|home| {
        root != global && root.is_dir()
            && fs::symlink_metadata(home).is_ok_and(|m| m.is_symlink() && m.uid() == fleetd_infra::peer::effective_uid())
            && home.parent().is_some_and(|p| fs::canonicalize(p).is_ok_and(|real| real == p))
    });
    let (root, global) = if let Some(home) = linked {
        let home = fs::canonicalize(home).map_err(|e| format!("{}: {e}", global.display()))?;
        let actual = home.join("_global");
        (actual.join(DEFAULT_ROOT_DIR), actual)
    } else {
        (root, global)
    };
    let estate = home_from_global(&global).map(|h| h.join("_global")).unwrap_or_else(|| global.clone());
    if let Ok(own) = fs::canonicalize(&estate) {
        check_seats(&root, &own, &mut warn)?;
        if root != global {
            check_seats(&global, &own, &mut warn)?;
        }
    }
    Ok((root, global))
}

fn check_seats(state: &Path, own: &Path, warn: &mut impl FnMut(String)) -> Result<(), String> {
    use fleetd_seats::record::{read_dir_names, record_read};
    let names = match read_dir_names(&state.join("seats")) {
        Ok(names) => names,
        Err(e) => {
            warn(format!("cannot check seat records: {e}"));
            return Ok(());
        }
    };
    for seat in names {
        let record = match record_read(state, &seat) {
            Ok(Some(record)) => record,
            Ok(None) => continue,
            Err(e) => {
                warn(format!("cannot check seat {seat}: {e}"));
                continue;
            }
        };
        let Some(path) = record.get("directory").and_then(|v| v.as_str()).map(Path::new).filter(|p| p.is_absolute()) else { continue };
        let directory = fleetd_infra::gcmounts::lenient_realpath(path);
        let Some(other) = directory.ancestors().find(|p| p.ends_with("_global")) else { continue };
        if other == own {
            continue;
        }
        for source in [other.join(DEFAULT_ROOT_DIR), other.to_path_buf()] {
            match record_read(&source, &seat) {
                Ok(Some(_)) => return Err(format!(
                    "refusing a copy of {}: seat {seat} still points there; for an empty trial run t=$(mktemp -d) && env -i HOME=\"$t\" FLEET_HOME=\"$t/.fleet\" ./fleetd",
                    other.display()
                )),
                Err(e) => warn(format!("cannot check seat {seat}: {e}")),
                Ok(None) => {}
            }
        }
    }
    Ok(())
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
/// `chat.rooms_in_ram` only selects placement for a fresh routed estate (default: disk).
/// Keep existing rooms and links, including dangling RAM links: `lay_private_chat` recreates
/// their targets and boot restore replays the journal. Never adopt or erase migration leftovers.
pub fn lay_chat_bus(global: &Path, state_root: &Path, chat_dir_rel: &str, rooms_in_ram: bool) -> Result<Option<String>, String> {
    lay_chat_bus_with(
        global,
        state_root,
        chat_dir_rel,
        rooms_in_ram,
        fleetd_infra::peer::effective_uid(),
        Path::new(fleetd_chat::rotate_flush::LIVE_BUS),
        fleetd_chat::rotate_flush::probe_ram_bus,
    )
}

/// Testable implementation of [`lay_chat_bus`] with injectable uid, RAM bus prefix, and host probe.
pub fn lay_chat_bus_with(
    global: &Path,
    state_root: &Path,
    chat_dir_rel: &str,
    rooms_in_ram: bool,
    me: u32,
    live_bus: &Path,
    probe: impl FnOnce() -> fleetd_chat::rotate_flush::RamBusEligibility,
) -> Result<Option<String>, String> {
    use fleetd_chat::rotate_flush::{estate_ram_bus_path_against, RamBusEligibility};
    use std::os::unix::fs::PermissionsExt;

    if global == state_root {
        return Ok(None);
    }
    let chat_dir_rel = chat_dir_rel.trim_end_matches('/');
    let chat_path = state_root.join(chat_dir_rel);
    if let Some(name) = chat_path.file_name().and_then(|name| name.to_str()) {
        let leftover = chat_path.with_file_name(format!(".{name}.from-ram"));
        if fs::symlink_metadata(&leftover).is_ok() {
            return Ok(Some(format!("chat: left possible migration data untouched at {}", leftover.display())));
        }
    }
    if !rooms_in_ram {
        return Ok(None);
    }

    match fs::symlink_metadata(&chat_path) {
        Ok(meta) if meta.file_type().is_symlink() => return Ok(None),
        Ok(meta) if meta.is_dir() => {
            return Ok(match probe() {
                RamBusEligibility::StayOnDisk { reason } => {
                    Some(format!("chat rooms stay on disk ({}): {reason}", chat_path.display()))
                }
                RamBusEligibility::UseRam { .. } => None,
            });
        }
        Ok(_) => return Ok(None),
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => {
            return Ok(Some(format!(
                "chat rooms stay on disk ({}): could not inspect chat path: {e}",
                chat_path.display()
            )));
        }
    }
    Ok(match probe() {
        RamBusEligibility::StayOnDisk { reason } => {
            Some(format!("chat rooms stay on disk ({}): {reason}", chat_path.display()))
        }
        RamBusEligibility::UseRam { shm_avail_bytes, total_ram_bytes } => {
            let target = estate_ram_bus_path_against(state_root, chat_dir_rel, me, live_bus);
            match DirBuilder::new().mode(0o700).create(&target) {
                Ok(()) => {}
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                    match fs::symlink_metadata(&target) {
                        Ok(m) if m.is_dir() && !m.file_type().is_symlink() && m.uid() == me => {
                            if m.mode() & 0o077 != 0 {
                                if let Err(e) = fs::set_permissions(&target, fs::Permissions::from_mode(0o700)) {
                                    return Ok(Some(format!(
                                        "chat rooms stay on disk ({}): {} could not be made private (0700): {e}",
                                        chat_path.display(),
                                        target.display()
                                    )));
                                }
                            }
                        }
                        Ok(m) if !m.is_dir() || m.file_type().is_symlink() => {
                            return Ok(Some(format!(
                                "chat rooms stay on disk ({}): {} is not a directory",
                                chat_path.display(),
                                target.display()
                            )));
                        }
                        Ok(m) => {
                            return Ok(Some(format!(
                                "chat rooms stay on disk ({}): {} belongs to uid {}, not {me}",
                                chat_path.display(),
                                target.display(),
                                m.uid()
                            )));
                        }
                        Err(e) => {
                            return Ok(Some(format!(
                                "chat rooms stay on disk ({}): could not inspect {}: {e}",
                                chat_path.display(),
                                target.display()
                            )));
                        }
                    }
                }
                Err(e) => {
                    return Ok(Some(format!(
                        "chat rooms stay on disk ({}): could not create {}: {e}",
                        chat_path.display(),
                        target.display()
                    )));
                }
            }
            if let Some(parent) = chat_path.parent() {
                if let Err(e) = DirBuilder::new().recursive(true).mode(0o700).create(parent) {
                    return Ok(Some(format!(
                        "chat rooms stay on disk ({}): could not create parent {}: {e}",
                        chat_path.display(),
                        parent.display()
                    )));
                }
            }
            match std::os::unix::fs::symlink(&target, &chat_path) {
                Ok(()) => Some(format!(
                    "chat rooms in RAM: {} -> {} ({} MiB free on {}, {} MiB RAM)",
                    chat_path.display(),
                    target.display(),
                    shm_avail_bytes >> 20,
                    live_bus.parent().unwrap_or_else(|| Path::new("/")).display(),
                    total_ram_bytes >> 20,
                )),
                Err(e) => Some(format!(
                    "chat rooms stay on disk ({}): could not link to {}: {e}",
                    chat_path.display(),
                    target.display()
                )),
            }
        }
    })
}

pub fn lay_private_chat(global: &Path, state_root: &Path, chat_dir_rel: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let mut seen: Vec<PathBuf> = Vec::new();
    let mut targets = vec![global.join("chat")];
    let link = state_root.join(chat_dir_rel);
    if fs::symlink_metadata(&link).is_ok_and(|m| m.file_type().is_symlink()) {
        if let Ok(to) = fs::read_link(&link) {
            targets.push(if to.is_absolute() { to } else { link.parent().unwrap_or(state_root).join(to) });
        }
    } else if state_root != global || chat_dir_rel != "chat" {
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

/// Lay `socket` a second time, in a folder that holds nothing else ([`fleetd_seats::recipe::BOX_SOCKET`]): `run/` itself also
/// holds the web tokens, and an agent whose project is walled off is given this folder in its place. Asked after every
/// bind, for a new socket is a new file; a running agent's box holds the folder, so it finds the new one there.
pub fn lay_box_socket(state_root: &Path, socket: &Path) -> Result<(), String> {
    let second = state_root.join(fleetd_seats::recipe::BOX_SOCKET);
    let fail = |e: io::Error| format!("{}: {e}", second.display());
    let dir = second.parent().unwrap_or(state_root);
    match DirBuilder::new().mode(0o700).create(dir) {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => return Err(fail(e)),
        _ => check_private(dir)?,
    }
    let fresh = second.with_extension("new");
    let _ = fs::remove_file(&fresh);
    fs::hard_link(socket, &fresh).and_then(|()| fs::rename(&fresh, &second)).map_err(fail)?;
    // A rename onto the same file does nothing, and leaves the first name.
    let _ = fs::remove_file(&fresh);
    Ok(())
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
        let notes = lay_private_chat(&global, &root, "chat");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&global.join("chat")), 0o700, "{notes:?}");
        assert_eq!(mode(&rooms), 0o700, "the rooms a dangling chat link names are made private: {notes:?}");
        assert!(notes.iter().any(|n| n.contains("0775") && n.contains("0700")), "a tightened dir is named: {notes:?}");
        fs::set_permissions(&rooms, fs::Permissions::from_mode(0o755)).unwrap();
        lay_private_chat(&global, &root, "chat");
        assert_eq!(mode(&rooms), 0o700, "rooms remade 0755 are tightened");
        assert!(lay_private_chat(&global, &root, "chat").is_empty(), "a private store is left alone and says nothing");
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
    fn startup_accepts_empty_linked_and_moved_homes_and_logs_unreadable_records() {
        let base = private_dir("g5-copy-check");
        let home = base.join(".fleet");
        let resolve = |fleet: &Path, notes: &mut Vec<String>| checked_roots(|key| match key {
            "HOME" => Some(base.clone()),
            "FLEET_HOME" => Some(fleet.to_path_buf()),
            _ => None,
        }, |note| notes.push(note));
        let mut notes = Vec::new();
        let (root, global) = resolve(&home, &mut notes).unwrap();
        assert!(!home.exists(), "the empty trial needs no prior setup");
        let seat = global.join("seats/alice");
        fs::create_dir_all(&seat).unwrap();
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        fs::create_dir(root.join("seats")).unwrap();
        let record = root.join("seats/alice.json");
        fs::write(&record, serde_json::json!({"directory": seat}).to_string()).unwrap();
        let alias = base.join("alias");
        std::os::unix::fs::symlink(&home, &alias).unwrap();
        for name in [&home, &alias] {
            let (state, estate) = resolve(name, &mut notes).unwrap();
            assert_eq!(estate, global);
            assert_eq!(state, root);
            check_private(&state).unwrap();
        }
        let moved = base.join("moved");
        fs::rename(&home, &moved).unwrap();
        let (state, _) = resolve(&moved, &mut notes).unwrap();
        check_private(&state).unwrap();
        assert!(notes.is_empty(), "{notes:?}");
        fs::write(state.join("seats/alice.json"), b"{").unwrap();
        resolve(&moved, &mut notes).unwrap();
        assert!(notes.iter().any(|s| s.contains("alice") && s.contains("unreadable")), "{notes:?}");
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn startup_needs_a_matching_foreign_record_even_through_a_directory_link() {
        let base = private_dir("g5-copy-other");
        let other = base.join("original/_global");
        let target = other.join("seats/alice");
        let own = base.join("trial/_global");
        fs::create_dir_all(&target).unwrap();
        fs::create_dir_all(own.join("seats")).unwrap();
        let alias = own.join("seats/alice");
        std::os::unix::fs::symlink(&target, &alias).unwrap();
        fs::write(own.join("seats/alice.json"), serde_json::json!({"directory": alias}).to_string()).unwrap();
        let resolve = || checked_roots(|k| (k == "FLEET_HOME").then(|| base.join("trial")), |_| {});
        fs::write(other.join("seats/bob.json"), "{}").unwrap();
        resolve().unwrap();
        let original = other.join("seats/alice.json");
        fs::write(&original, "{").unwrap();
        resolve().unwrap();
        fs::write(original, "{}").unwrap();
        assert!(resolve().unwrap_err().contains("alice"));
        fs::remove_dir_all(base).unwrap();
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

    #[test]
    fn lay_chat_bus_links_fresh_estate_into_ram_and_leaves_existing_hub_link_alone() {
        use fleetd_chat::rotate_flush::{estate_ram_bus_path_against, is_ram_bus_against, RamBusEligibility::UseRam};
        let base = std::env::temp_dir().join(format!("g5-chat-bus-ram-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let (shm, me) = (base.join("shm"), fleetd_infra::peer::effective_uid());
        let live_bus = shm.join("fleet-chat");
        let ok = || UseRam { shm_avail_bytes: 1024 << 20, total_ram_bytes: 8192 << 20 };
        fs::create_dir_all(&shm).unwrap();
        let (g1, r1) = (base.join("e1/_global"), base.join("e1/_global/fleetd-front"));
        fs::create_dir_all(&r1).unwrap();
        let note = lay_chat_bus_with(&g1, &r1, "chat", true, me, &live_bus, ok).unwrap().unwrap();
        assert!(note.contains("chat rooms in RAM"), "{note}");
        let expected = estate_ram_bus_path_against(&r1, "chat", me, &live_bus);
        assert_eq!(fs::read_link(r1.join("chat")).unwrap(), expected);
        assert_eq!(fs::metadata(&expected).unwrap().permissions().mode() & 0o777, 0o700);
        assert!(is_ram_bus_against(&r1.join("chat"), &live_bus));
        // Second estate gets distinct path; dangling link after reboot stays untouched & target recreates; hub link untouched.
        let (g2, r2) = (base.join("e2/_global"), base.join("e2/_global/fleetd-front"));
        fs::create_dir_all(&r2).unwrap();
        let _ = lay_chat_bus_with(&g2, &r2, "chat", true, me, &live_bus, ok).unwrap().unwrap();
        assert_ne!(fs::read_link(r2.join("chat")).unwrap(), expected);
        fs::remove_dir_all(&expected).unwrap();
        assert_eq!(lay_chat_bus_with(&g1, &r1, "chat", true, me, &live_bus, || panic!("reprobed")).unwrap(), None);
        let _ = lay_private_chat(&g1, &r1, "chat");
        assert!(expected.is_dir());
        let (hg, hr) = (base.join("hub/_global"), base.join("hub/_global/fleetd-front"));
        fs::create_dir_all(&hr).unwrap();
        std::os::unix::fs::symlink(&live_bus, hr.join("chat")).unwrap();
        assert_eq!(lay_chat_bus_with(&hg, &hr, "chat", true, me, &live_bus, || panic!("hub")).unwrap(), None);
        assert_eq!(fs::read_link(hr.join("chat")).unwrap(), live_bus);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn lay_chat_bus_keeps_low_ram_or_macos_on_disk_and_says_why() {
        use fleetd_chat::rotate_flush::{estate_ram_bus_path_against, RamBusEligibility::{StayOnDisk, UseRam}};
        let base = std::env::temp_dir().join(format!("g5-chat-bus-disk-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let (shm, me) = (base.join("shm"), fleetd_infra::peer::effective_uid());
        let live_bus = shm.join("fleet-chat");
        let (global, root) = (base.join("low/_global"), base.join("low/_global/fleetd-front"));
        fs::create_dir_all(&shm).unwrap();
        fs::create_dir_all(&root).unwrap();
        let low = lay_chat_bus_with(&global, &root, "chat", true, me, &live_bus, || StayOnDisk { reason: "total RAM is 1024 MiB".into() }).unwrap().unwrap();
        assert!(low.contains("chat rooms stay on disk") && low.contains("1024 MiB"), "{low}");
        let _ = lay_private_chat(&global, &root, "chat");
        assert!(!fs::symlink_metadata(root.join("chat")).unwrap().file_type().is_symlink());
        let mac = lay_chat_bus_with(&global, &root, "chat", true, me, &live_bus, || StayOnDisk { reason: "macOS has no /dev/shm".into() }).unwrap().unwrap();
        assert!(mac.contains("chat rooms stay on disk") && mac.contains("macOS"), "{mac}");
        // Single-root FLEETD_STATE_ROOT stays on disk; non-dir at target falls back to disk loudly.
        assert_eq!(lay_chat_bus_with(&global, &global, "chat", true, me, &live_bus, || UseRam { shm_avail_bytes: 1 << 30, total_ram_bytes: 8 << 30 }).unwrap(), None);
        let (hg, hr) = (base.join("h/_global"), base.join("h/_global/fleetd-front"));
        fs::create_dir_all(&hr).unwrap();
        fs::write(estate_ram_bus_path_against(&hr, "chat", me, &live_bus), b"x").unwrap();
        let fb = lay_chat_bus_with(&hg, &hr, "chat", true, me, &live_bus, || UseRam { shm_avail_bytes: 1 << 30, total_ram_bytes: 8 << 30 }).unwrap().unwrap();
        assert!(fb.contains("chat rooms stay on disk") && fb.contains("not a directory"), "{fb}");
        let _ = fs::remove_dir_all(&base);
    }

    // danger: lost-data: fresh estates must stay on disk when chat.rooms_in_ram is false.
    #[test]
    fn lay_chat_bus_off_keeps_fresh_estate_on_disk() {
        use fleetd_chat::rotate_flush::estate_ram_bus_path_against;
        let base = std::env::temp_dir().join(format!("g5-chat-bus-off-fresh-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let (shm, me) = (base.join("shm"), fleetd_infra::peer::effective_uid());
        let live_bus = shm.join("fleet-chat");
        let (global, root) = (base.join("e/_global"), base.join("e/_global/fleetd-front"));
        fs::create_dir_all(&shm).unwrap();
        fs::create_dir_all(&root).unwrap();
        assert_eq!(lay_chat_bus_with(&global, &root, "chat", false, me, &live_bus, || panic!("must not probe RAM when rooms_in_ram is false")).unwrap(), None);
        assert!(fs::symlink_metadata(root.join("chat")).is_err(), "no symlink created when rooms_in_ram is false");
        let ram_target = estate_ram_bus_path_against(&root, "chat", me, &live_bus);
        assert!(!ram_target.exists(), "no RAM dir created when rooms_in_ram is false");
        let _ = lay_private_chat(&global, &root, "chat");
        let meta = fs::symlink_metadata(root.join("chat")).unwrap();
        assert!(meta.is_dir() && !meta.file_type().is_symlink(), "fresh estate chat dir must live on disk");
        let marker = root.join(".chat.from-ram.verified");
        fs::write(&marker, b"unrelated file\0").unwrap();
        assert_eq!(lay_chat_bus(&global, &root, "chat", false).unwrap(), None);
        assert_eq!(fs::read(marker).unwrap(), b"unrelated file\0");
        let _ = fs::remove_dir_all(&base);
    }

    // danger: lost-data: switching off RAM must not touch an existing link or its siblings.
    #[test]
    fn lay_chat_bus_off_keeps_existing_ram_and_unrelated_files() {
        use fleetd_chat::rotate_flush::{estate_ram_bus_path_against, RamBusEligibility::UseRam};
        let base = std::env::temp_dir().join(format!("g5-chat-bus-off-mig-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let (shm, me) = (base.join("shm"), fleetd_infra::peer::effective_uid());
        let live_bus = shm.join("fleet-chat");
        let (global, root) = (base.join("e/_global"), base.join("e/_global/fleetd-front"));
        fs::create_dir_all(&shm).unwrap();
        fs::create_dir_all(&root).unwrap();
        let ok = || UseRam { shm_avail_bytes: 1024 << 20, total_ram_bytes: 8192 << 20 };
        let _ = lay_chat_bus_with(&global, &root, "chat", true, me, &live_bus, ok).unwrap().unwrap();
        let ram_dir = estate_ram_bus_path_against(&root, "chat", me, &live_bus);
        let sibling = root.join(".chat.from-ram");
        fs::write(&sibling, b"unrelated").unwrap();
        fs::write(ram_dir.join("ordinary"), b"live").unwrap();
        let note = lay_chat_bus_with(&global, &root, "chat", false, me, &live_bus, || panic!("no probe")).unwrap().unwrap();
        assert_eq!(fs::read(&sibling).unwrap(), b"unrelated");
        assert!(note.contains(".chat.from-ram"), "{note}");
        assert_eq!(fs::read_link(root.join("chat")).unwrap(), ram_dir);
        assert_eq!(fs::read(ram_dir.join("ordinary")).unwrap(), b"live");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn lay_chat_bus_off_leaves_hand_placed_hub_symlink_untouched() {
        let base = std::env::temp_dir().join(format!("g5-chat-bus-off-hub-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let (shm, me) = (base.join("shm"), fleetd_infra::peer::effective_uid());
        let live_bus = shm.join("fleet-chat");
        fs::create_dir_all(&live_bus).unwrap();
        fs::write(live_bus.join("ops.jsonl"), b"{\"id\":\"000000000041\",\"ts\":\"2026-12-31T01:00:00Z\",\"from\":\"h\",\"text\":\"hub\"}\n").unwrap();
        let (hg, hr) = (base.join("hub/_global"), base.join("hub/_global/fleetd-front"));
        fs::create_dir_all(&hr).unwrap();
        std::os::unix::fs::symlink(&live_bus, hr.join("chat")).unwrap();
        assert_eq!(lay_chat_bus_with(&hg, &hr, "chat", false, me, &live_bus, || panic!("hub must not probe")).unwrap(), None);
        assert!(fs::symlink_metadata(hr.join("chat")).unwrap().file_type().is_symlink(), "hub symlink must remain a symlink");
        assert_eq!(fs::read_link(hr.join("chat")).unwrap(), live_bus);
        assert!(live_bus.join("ops.jsonl").exists(), "hub RAM dir untouched");
        // Another operator-placed symlink to a custom directory also stays untouched.
        let custom = base.join("custom-chat");
        fs::create_dir_all(&custom).unwrap();
        let (cg, cr) = (base.join("cust/_global"), base.join("cust/_global/fleetd-front"));
        fs::create_dir_all(&cr).unwrap();
        std::os::unix::fs::symlink(&custom, cr.join("chat")).unwrap();
        assert_eq!(lay_chat_bus_with(&cg, &cr, "chat", false, me, &live_bus, || panic!("custom must not probe")).unwrap(), None);
        assert_eq!(fs::read_link(cr.join("chat")).unwrap(), custom);
        let _ = fs::remove_dir_all(&base);
    }

    // danger: lost-data: boot restore needs the original link even when RAM placement is now off.
    #[test]
    fn lay_chat_bus_off_recovers_dangling_auto_ram_symlink_from_journal() {
        use fleetd_chat::rotate_flush::{estate_ram_bus_path_against, log_flush, RamBusEligibility::UseRam};
        let base = std::env::temp_dir().join(format!("g5-chat-bus-off-dang-{}-{}", std::process::id(), fleetd_infra::crypto::hex_encode(&fleetd_infra::crypto::random_bytes::<4>().unwrap())));
        let (shm, me) = (base.join("shm"), fleetd_infra::peer::effective_uid());
        let live_bus = shm.join("fleet-chat");
        let (global, root) = (base.join("e/_global"), base.join("e/_global/fleetd-front"));
        fs::create_dir_all(&shm).unwrap();
        fs::create_dir_all(&root).unwrap();
        let ok = || UseRam { shm_avail_bytes: 1024 << 20, total_ram_bytes: 8192 << 20 };
        let _ = lay_chat_bus_with(&global, &root, "chat", true, me, &live_bus, ok).unwrap().unwrap();
        let ram_dir = estate_ram_bus_path_against(&root, "chat", me, &live_bus);
        let ts = fleetd_infra::time::UtcTimestamp::now().map(fleetd_infra::time::UtcTimestamp::format_utc_seconds).unwrap();
        let row = format!("{}\n", serde_json::json!({"id": "000000000051", "ts": ts, "from": "a", "text": "journaled before reboot"}));
        fs::write(ram_dir.join("ops.jsonl"), &row).unwrap();
        let store = fleetd_chat::ChatStore::new(root.join("chat"), &root).with_settings_root(&global);
        log_flush(&store, None, None).unwrap();
        // Simulate reboot: tmpfs wiped, leaving dangling per-estate symlink.
        fs::remove_dir_all(&ram_dir).unwrap();
        assert!(!ram_dir.exists() && fs::symlink_metadata(root.join("chat")).unwrap().file_type().is_symlink());

        let staging = root.join(".chat.from-ram");
        let marker = root.join(".chat.from-ram.verified");
        fs::create_dir(&staging).unwrap();
        fs::write(staging.join("ordinary"), b"only copy").unwrap();
        fs::write(&marker, b"verified\n").unwrap();
        let note = lay_chat_bus_with(&global, &root, "chat", false, me, &live_bus, || panic!("no probe")).unwrap().unwrap();
        assert_eq!(fs::read_link(root.join("chat")).unwrap(), ram_dir);
        assert!(note.contains(".chat.from-ram"), "{note}");
        assert!(!ram_dir.exists());
        let _ = lay_private_chat(&global, &root, "chat");
        assert!(fleetd_chat::rotate_flush::is_ram_bus_against(&root.join("chat"), &live_bus));
        let report = fleetd_chat::rotate_flush::ensure_boot_restored(&store).unwrap().unwrap();
        assert_eq!(report.rows_restored, 1);
        assert_eq!(fs::read(&marker).unwrap(), b"verified\n");
        assert_eq!(fs::read(staging.join("ordinary")).unwrap(), b"only copy");
        let got = fs::read_to_string(root.join("chat/ops.jsonl")).unwrap();
        assert!(got.contains("journaled before reboot"), "got: {got}");
        let _ = fs::remove_dir_all(&base);
    }
}
