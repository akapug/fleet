//go:build linux

package main

import (
	"bytes"
	"errors"
	"fmt"
	"os"
	"strconv"
	"strings"
	"syscall"
)

// chatFiltered says why this process's stdout may not reach its reader whole, or "" when nothing filters it: a pipe that
// another process of this session holds open (pull_delivery.filtered). A process exiting mid-scan is skipped; a table that
// cannot be read says so.
func chatFiltered() string {
	st, err := os.Stdout.Stat()
	if err != nil {
		return "its stdout could not be examined (" + err.Error() + ")"
	}
	if st.Mode()&os.ModeNamedPipe == 0 {
		return ""
	}
	sys, ok := st.Sys().(*syscall.Stat_t)
	if !ok {
		return "its stdout could not be examined (no inode)"
	}
	link := fmt.Sprintf("pipe:[%d]", sys.Ino)
	mine := map[int]bool{os.Getpid(): true}
	for pid := os.Getppid(); pid > 1 && !mine[pid]; {
		mine[pid] = true
		ppid, _, err := procStat(pid)
		if err != nil {
			return "its stdout could not be examined (" + err.Error() + ")"
		}
		pid = ppid
	}
	_, session, err := procStat(os.Getpid())
	if err != nil {
		return "its stdout could not be examined (" + err.Error() + ")"
	}
	dir, err := os.Open("/proc")
	if err != nil {
		return "its stdout could not be examined (" + err.Error() + ")"
	}
	names, err := dir.Readdirnames(-1)
	dir.Close()
	if err != nil {
		return "its stdout could not be examined (" + err.Error() + ")"
	}
	for _, name := range names {
		if len(name) == 0 || name[0] < '0' || name[0] > '9' {
			continue
		}
		pid, err := strconv.Atoi(name)
		if err != nil || mine[pid] {
			continue
		}
		if sess, ok := procSession(pid); !ok || sess != session {
			continue
		}
		fds, err := os.ReadDir(fmt.Sprintf("/proc/%d/fd", pid))
		if err != nil {
			if errors.Is(err, os.ErrNotExist) || procEnded(pid) {
				continue
			}
			return "its stdout could not be examined (" + err.Error() + ")"
		}
		for _, fd := range fds {
			if target, err := os.Readlink(fmt.Sprintf("/proc/%d/fd/%s", pid, fd.Name())); err == nil && target == link {
				return fmt.Sprintf("its output is piped to another program (pid %d), which may not show every row", pid)
			}
		}
	}
	return ""
}

// procSession returns pid's session id via getsid(2) without opening /proc/<pid>/stat.
// On ESRCH the process exited mid-scan; any other errno falls back to procStat so
// restrictive seccomp/LSM policies keep the original /proc behavior.
func procSession(pid int) (int, bool) {
	if pid <= 0 {
		return 0, false
	}
	r1, _, errno := syscall.Syscall(syscall.SYS_GETSID, uintptr(pid), 0, 0)
	if errno == 0 {
		return int(r1), true
	}
	if errno == syscall.ESRCH {
		return 0, false
	}
	_, sess, err := procStat(pid)
	if err != nil {
		return 0, false
	}
	return sess, true
}

// procEnded says that pid is gone or is ending: one that has given up its memory (field 23, vsize, reads 0) holds no
// pipe for anybody, and the kernel gives its fd folder to root, so the look into it is refused.
func procEnded(pid int) bool {
	raw, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
	if err != nil {
		return errors.Is(err, os.ErrNotExist) || errors.Is(err, syscall.ESRCH)
	}
	rest := strings.Fields(string(raw[bytes.LastIndexByte(raw, ')')+1:]))
	return len(rest) > 20 && rest[20] == "0"
}

// procStat reads (ppid, session) from a stat line; the command name may hold spaces and parentheses, so the fields are
// read after its last ')'.
func procStat(pid int) (int, int, error) {
	raw, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
	if err != nil {
		return 0, 0, err
	}
	rest := strings.Fields(string(raw[bytes.LastIndexByte(raw, ')')+1:]))
	if len(rest) < 4 {
		return 0, 0, errors.New("short stat line")
	}
	ppid, err := strconv.Atoi(rest[1])
	if err != nil {
		return 0, 0, err
	}
	session, err := strconv.Atoi(rest[3])
	if err != nil {
		return 0, 0, err
	}
	return ppid, session, nil
}
