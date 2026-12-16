//go:build !unix

package hookcount

import "os"

// No flock off unix: the counter proceeds unlocked, which its contract
// already allows ("best-effort flock ... proceed unlocked on failure").
func tryLock(f *os.File) bool { return false }

func unlock(f *os.File) {}
