//! A connection that comes from an address of the test's choice, as another device's does: std names none of its own.
use crate::phoneline::sockaddr;
use std::io;
use std::net::{Ipv4Addr, SocketAddrV4, TcpStream};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

#[allow(unsafe_code)]
pub fn dial_from(from: Ipv4Addr, to: SocketAddrV4) -> io::Result<TcpStream> {
    let done = |rc: libc::c_int| if rc < 0 { Err(io::Error::last_os_error()) } else { Ok(rc) };
    let (from, to) = (sockaddr(SocketAddrV4::new(from, 0)), sockaddr(to));
    let len = size_of_val(&to) as libc::socklen_t;
    // SAFETY: socket(2) takes plain integers and its descriptor is owned here at once; both addresses are live and `len` long.
    unsafe {
        let socket = OwnedFd::from_raw_fd(done(libc::socket(libc::AF_INET, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0))?);
        done(libc::bind(socket.as_raw_fd(), std::ptr::from_ref(&from).cast(), len))?;
        done(libc::connect(socket.as_raw_fd(), std::ptr::from_ref(&to).cast(), len))?;
        Ok(socket.into())
    }
}
