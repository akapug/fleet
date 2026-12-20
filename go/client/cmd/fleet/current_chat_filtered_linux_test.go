//go:build linux

package main

import (
	"os"
	"testing"
)

// On Linux, the /proc-backed procStat helper remains compiled and functional.
func TestCurrentChatFilteredLinuxProcStat(t *testing.T) {
	ppid, sess, err := procStat(os.Getpid())
	if err != nil || ppid <= 0 || sess <= 0 {
		t.Fatalf("procStat(self) = (%d, %d, %v), want positive ppid/session and nil err", ppid, sess, err)
	}
}
