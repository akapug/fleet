//go:build !linux

package main

import "syscall"

func statfsBlockUnit(fs *syscall.Statfs_t) int64 {
	return int64(fs.Bsize)
}
