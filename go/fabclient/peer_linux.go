package fabclient

import (
	"net"
	"syscall"
)

const peerUIDReads = true

// peerUID is the user at the other end of a unix socket. A var so a test names another.
var peerUID = func(conn net.Conn) (int, bool) {
	unix, ok := conn.(*net.UnixConn)
	if !ok {
		return 0, false
	}
	raw, err := unix.SyscallConn()
	if err != nil {
		return 0, false
	}
	var peer *syscall.Ucred
	if raw.Control(func(fd uintptr) {
		peer, err = syscall.GetsockoptUcred(int(fd), syscall.SOL_SOCKET, syscall.SO_PEERCRED)
	}) != nil || err != nil {
		return 0, false
	}
	return int(peer.Uid), true
}
