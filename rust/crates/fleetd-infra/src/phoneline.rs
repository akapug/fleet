//! What the line of a phone's calls needs from the system: a listener tied to one network device, a wait on several files,
//! and a child that is handed an open connection and one line of words, and nothing else of this process.
use std::ffi::CString;
use std::fs::File;
use std::io;
use std::net::{SocketAddr, TcpListener};
use std::os::fd::{AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn done(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc) }
}

#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub(crate) fn sockaddr(at: std::net::SocketAddrV4) -> libc::sockaddr_in {
    // SAFETY: sockaddr_in is plain numbers, for which all zeros is a value.
    let mut to: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    to.sin_family = libc::AF_INET as libc::sa_family_t;
    to.sin_port = at.port().to_be();
    to.sin_addr.s_addr = u32::from_ne_bytes(at.ip().octets());
    to
}

/// A listener on `addr` that takes only what comes in by the network device `device` (SO_BINDTODEVICE), with `waiting`
/// connections at most in its queue. A system or device that gives no such tie is an error, never a listener without it.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn listen_on_device(device: &str, addr: SocketAddr, waiting: i32) -> io::Result<TcpListener> {
    let SocketAddr::V4(v4) = addr else { return Err(io::Error::new(io::ErrorKind::InvalidInput, "an IPv4 address is needed")) };
    let name = CString::new(device)?;
    // SAFETY: socket(2) takes plain integers; the new descriptor is owned here at once.
    let socket = unsafe { OwnedFd::from_raw_fd(done(libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK, 0))?) };
    let fd = socket.as_raw_fd();
    let on: libc::c_int = 1;
    // SAFETY: each option's value is a live buffer of exactly the length given.
    unsafe {
        done(libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_REUSEADDR, std::ptr::from_ref(&on).cast(), size_of_val(&on) as libc::socklen_t))?;
        done(libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_BINDTODEVICE, name.as_ptr().cast(), name.as_bytes_with_nul().len() as libc::socklen_t))?;
    }
    let to = sockaddr(v4);
    // SAFETY: `to` is a live sockaddr_in of the length given.
    unsafe {
        done(libc::bind(fd, std::ptr::from_ref(&to).cast(), size_of_val(&to) as libc::socklen_t))?;
        done(libc::listen(fd, waiting))?;
    }
    Ok(TcpListener::from(socket))
}

#[cfg(not(target_os = "linux"))]
pub fn listen_on_device(_: &str, _: SocketAddr, _: i32) -> io::Result<TcpListener> {
    Err(io::ErrorKind::Unsupported.into())
}

/// Wait until one of `files` has something to read (or has ended), or `most` is over. -> which have.
#[allow(unsafe_code)]
pub fn readable(files: &[BorrowedFd<'_>], most: Duration) -> io::Result<Vec<bool>> {
    let mut asked: Vec<libc::pollfd> = files.iter().map(|f| libc::pollfd { fd: f.as_raw_fd(), events: libc::POLLIN, revents: 0 }).collect();
    let most = libc::c_int::try_from(most.as_millis()).unwrap_or(libc::c_int::MAX);
    // SAFETY: `asked` is a live array of that many pollfd.
    match done(unsafe { libc::poll(asked.as_mut_ptr(), asked.len() as libc::nfds_t, most) }) {
        Err(e) if e.kind() != io::ErrorKind::Interrupted => Err(e),
        _ => Ok(asked.iter().map(|a| a.revents != 0).collect()),
    }
}

/// Start `words` in a process group of its own. File 3 is `line`, file 4 is `note`; files 0 and 1 are /dev/null, file 2 is
/// `log` or without one /dev/null, and no other file of this process stays open in it. Its environment is PATH, LANG and HOME (`home`), and SIGTERM, SIGINT and SIGHUP
/// act on it although this process holds them back for itself. The system kills it when the
/// thread that starts it here ends, however that comes about: call this from a thread that outlives the child.
#[cfg(target_os = "linux")]
#[allow(unsafe_code)]
pub fn start_child(words: &[String], home: &Path, line: OwnedFd, note: OwnedFd, log: Option<File>) -> io::Result<Child> {
    use std::os::unix::process::CommandExt;
    let (program, args) = words.split_first().ok_or(io::ErrorKind::InvalidInput)?;
    let word = |key: &str, other: &str| std::env::var_os(key).unwrap_or_else(|| other.into());
    // Files 3 and 4 stay taken while the child is started, so that none of Command's own files is put there and lost below.
    let mut taken = Vec::new();
    while let Ok(file) = File::open("/dev/null") {
        if file.as_raw_fd() > 4 { break }
        taken.push(file);
    }
    let mut cmd = Command::new(program);
    cmd.args(args).env_clear().env("PATH", word("PATH", "/usr/bin:/bin")).env("LANG", word("LANG", "C.UTF-8")).env("HOME", home)
        .current_dir(home).stdin(Stdio::from(line)).stdout(Stdio::from(note)).stderr(log.map_or_else(Stdio::null, Stdio::from)).process_group(0);
    // SAFETY: getpid(2) takes nothing.
    let console = unsafe { libc::getpid() };
    // SAFETY: only async-signal-safe calls, on integers and a static path, run between fork and exec.
    unsafe {
        cmd.pre_exec(move || {
            done(libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL as libc::c_ulong, 0, 0, 0))?;
            if libc::getppid() != console {
                libc::_exit(1);
            }
            // The server holds SIGTERM back on every thread, and a mask survives exec: without this no child is told to hang up.
            crate::managed_process::restore_control_signals()?;
            // dup2 leaves the copy open over exec; everything from 5 on closes there.
            done(libc::dup2(0, 3))?;
            done(libc::dup2(1, 4))?;
            let null = done(libc::open(c"/dev/null".as_ptr(), libc::O_RDWR | libc::O_CLOEXEC))?;
            done(libc::dup2(null, 0))?;
            done(libc::dup2(null, 1))?;
            done(libc::syscall(libc::SYS_close_range, 5u32, u32::MAX, libc::CLOSE_RANGE_CLOEXEC) as libc::c_int)?;
            Ok(())
        });
    }
    cmd.spawn()
}

#[cfg(not(target_os = "linux"))]
pub fn start_child(_: &[String], _: &Path, _: OwnedFd, _: OwnedFd, _: Option<File>) -> io::Result<Child> {
    Err(io::ErrorKind::Unsupported.into())
}
