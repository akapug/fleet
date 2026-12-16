//go:build linux

package main

import "syscall"

func statStamp(st *syscall.Stat_t) []int64 {
	return []int64{st.Mtim.Nano(), st.Ctim.Nano(), st.Size, int64(st.Ino)}
}
