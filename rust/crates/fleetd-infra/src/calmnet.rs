//! A browser that looks at pages of this computer does not hear when one of its networks comes or goes.
//!
//! Chromium drops every open connection when any address of the computer changes (`ERR_NETWORK_CHANGED`), the ones
//! to 127.0.0.1 too, and a page that was loading stays without the script or part it lost. A container that starts
//! or ends changes one, so on a box that runs containers the walk of the pages found faults no page has. It hears
//! of a change on a netlink socket and, without one, holds the network for steady: so it gets none.

use std::process::Command;

/// The child, and what it starts, gets EAFNOSUPPORT for a netlink socket. Only on Linux; nothing else is kept from it.
#[cfg(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64")))]
#[allow(unsafe_code)]
pub fn hears_no_network_change(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    const fn op(code: u32, jt: u8, jf: u8, k: u32) -> libc::sock_filter { libc::sock_filter { code: code as u16, jt, jf, k } }
    const LOAD: u32 = libc::BPF_LD | libc::BPF_W | libc::BPF_ABS;
    const SAME: u32 = libc::BPF_JMP | libc::BPF_JEQ | libc::BPF_K;
    const END: u32 = libc::BPF_RET | libc::BPF_K;
    // seccomp_data: the call's number at 0, its first argument at 16 (the low half first, both computers are little-endian).
    static RULES: [libc::sock_filter; 6] = [
        op(LOAD, 0, 0, 0),
        op(SAME, 0, 3, libc::SYS_socket as u32),
        op(LOAD, 0, 0, 16),
        op(SAME, 0, 1, libc::AF_NETLINK as u32),
        op(END, 0, 0, libc::SECCOMP_RET_ERRNO | libc::EAFNOSUPPORT as u32),
        op(END, 0, 0, libc::SECCOMP_RET_ALLOW),
    ];
    // SAFETY: runs between fork and exec, and makes two prctl calls on a static table: no allocation, no lock.
    unsafe {
        cmd.pre_exec(|| {
            let table = libc::sock_fprog { len: RULES.len() as u16, filter: RULES.as_ptr().cast_mut() };
            // One that cannot be set leaves the browser as it was: it still shows the page.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) == 0 {
                libc::prctl(libc::PR_SET_SECCOMP, libc::SECCOMP_MODE_FILTER, &raw const table);
            }
            Ok(())
        });
    }
}

#[cfg(not(all(target_os = "linux", any(target_arch = "x86_64", target_arch = "aarch64"))))]
pub fn hears_no_network_change(_cmd: &mut Command) {}
