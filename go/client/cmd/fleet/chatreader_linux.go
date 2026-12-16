package main

import (
	"syscall"
	"unsafe"
)

// chatWaitNoReader is why nothing could read this wait's ring, seen on its own fd 1 before it calls, or "": a closed stdout,
// /dev/null, or a pipe whose reader has gone (poll answers POLLERR on its write end). fleetd asks the rest of it of the caller's
// pid (fleetd/waiters.py `unread`): a file whose launching tool call ended, a --follow writing a file (fleet/446).
func chatWaitNoReader() string {
	var st syscall.Stat_t
	if err := syscall.Fstat(1, &st); err != nil {
		if err == syscall.EBADF {
			return "its stdout is closed"
		}
		return ""
	}
	switch st.Mode & syscall.S_IFMT {
	case syscall.S_IFCHR:
		var null syscall.Stat_t
		if syscall.Stat("/dev/null", &null) == nil && null.Mode&syscall.S_IFMT == syscall.S_IFCHR && null.Rdev == st.Rdev {
			return "its stdout is /dev/null"
		}
	case syscall.S_IFIFO:
		fds := [1]struct {
			fd      int32
			events  int16
			revents int16
		}{{fd: 1, events: 0x4}} // POLLOUT
		var zero syscall.Timespec
		n, _, errno := syscall.Syscall6(syscall.SYS_PPOLL, uintptr(unsafe.Pointer(&fds[0])), 1, uintptr(unsafe.Pointer(&zero)), 0, 0, 0)
		if errno == 0 && n == 1 && fds[0].revents&0x8 != 0 { // POLLERR: no reader holds the read end
			return "its stdout is a pipe whose reader has gone"
		}
	}
	return ""
}
