//go:build linux

package main

import "syscall"

func statfsBlockUnit(fs *syscall.Statfs_t) int64 {
	if fs.Frsize > 0 {
		return int64(fs.Frsize)
	}
	return int64(fs.Bsize)
}
