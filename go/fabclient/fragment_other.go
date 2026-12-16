//go:build !linux

package fabclient

import "syscall"

// The unit a statfs answer counts its blocks in: macOS has no f_frsize, its f_bsize is that unit.
func fragmentSize(st *syscall.Statfs_t) int64 { return int64(st.Bsize) }
