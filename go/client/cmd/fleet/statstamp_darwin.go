//go:build darwin

package main

import "syscall"

func statStamp(st *syscall.Stat_t) []int64 {
	return []int64{st.Mtimespec.Nano(), st.Ctimespec.Nano(), st.Size, int64(st.Ino)}
}
