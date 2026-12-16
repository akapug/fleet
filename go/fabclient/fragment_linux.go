package fabclient

import "syscall"

// The unit a statfs answer counts its blocks in.
func fragmentSize(st *syscall.Statfs_t) int64 { return int64(st.Frsize) }
