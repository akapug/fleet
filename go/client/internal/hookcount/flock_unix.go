//go:build unix

package hookcount

import (
	"os"
	"syscall"
)

// tryLock takes an exclusive nonblocking flock on an already-open file.
// false means "proceed unlocked" — the counter's mutual exclusion is
// best-effort by contract.
func tryLock(f *os.File) bool {
	return syscall.Flock(int(f.Fd()), syscall.LOCK_EX|syscall.LOCK_NB) == nil
}

func unlock(f *os.File) {
	_ = syscall.Flock(int(f.Fd()), syscall.LOCK_UN)
}
