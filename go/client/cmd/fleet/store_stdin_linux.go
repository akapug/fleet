package main

import (
	"os"
	"syscall"
	"time"
)

func storeStdinReady(window time.Duration) bool {
	if st, err := os.Stdin.Stat(); err != nil || st.Mode()&os.ModeCharDevice != 0 {
		return false // a terminal is never an implicit prompt body
	}
	var read syscall.FdSet
	read.Bits[0] = 1
	wait := syscall.NsecToTimeval(window.Nanoseconds())
	n, err := syscall.Select(1, &read, nil, nil, &wait)
	return err == nil && n > 0
}
