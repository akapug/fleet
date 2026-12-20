//go:build linux

package main

import "syscall"

func rungWaitPeerCred(fd int) (*rungWaitPeer, error) {
	u, err := syscall.GetsockoptUcred(fd, syscall.SOL_SOCKET, syscall.SO_PEERCRED)
	if err != nil || u == nil {
		return nil, err
	}
	return &rungWaitPeer{Pid: u.Pid, Uid: u.Uid, Gid: u.Gid}, nil
}
