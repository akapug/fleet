package fabd

import (
	"bytes"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"sync/atomic"
	"syscall"
	"time"
)

// masterUnit is the command that runs an ssh in a scope of its own, or nil where no user systemd answers. A var so
// a test names its own.
var masterUnit = func() []string {
	run, err := exec.LookPath("systemd-run")
	if err != nil {
		return nil
	}
	if _, err := os.Stat(os.Getenv("XDG_RUNTIME_DIR") + "/bus"); err != nil {
		return nil
	}
	return []string{run, "--user", "--scope", "--quiet", "--collect", "--slice=" + masterSlice, "--"}
}

// masterSlice holds those scopes: the tier the tools' own work runs in, with its CPU class and memory line. With no slice
// named systemd puts a scope beside the desktop's apps, where the tier guard froze each connection and moved it here.
// The slice itself and not one below it: a slice below it ends with its last scope, and a scope asked for meanwhile is refused.
const masterSlice = "agents-tools.slice"

// masterUnitOff is set once a scope was refused in this process: its next masters are made without one.
var masterUnitOff atomic.Bool

// masterStands says whether some process listens at path. ssh takes over the socket a killed master left, so that file
// alone is no master.
func masterStands(path string) bool {
	st, err := os.Stat(path)
	if err != nil || st.Mode()&os.ModeSocket == 0 {
		return err == nil
	}
	conn, err := net.DialTimeout("unix", path, time.Second)
	if err == nil {
		conn.Close()
	}
	return !errors.Is(err, syscall.ECONNREFUSED) && !errors.Is(err, os.ErrNotExist)
}

// inUnit waits for the unit's command to become ssh (systemd-run --scope execs it in place): not in once it ended before
// that, late once it took longer than limit.
func inUnit(pid int, runner string, limit time.Duration) (in, late bool) {
	comm := filepath.Base(runner)
	comm = "(" + comm[:min(len(comm), 15)] + ") "
	for end := time.Now().Add(limit); ; time.Sleep(5 * time.Millisecond) {
		stat, err := os.ReadFile(fmt.Sprintf("/proc/%d/stat", pid))
		if err != nil {
			return false, false
		}
		_, state, waiting := bytes.Cut(stat, []byte(comm))
		if !waiting {
			return true, false
		}
		if ended := bytes.HasPrefix(state, []byte("Z")); ended || time.Now().After(end) {
			return false, !ended
		}
	}
}

// retireMaster is dropMaster for the master a call was on: a fresh one another caller made at path since is left standing.
func retireMaster(path string, was os.FileInfo) {
	if was == nil {
		return
	}
	dropMaster(path, was)
}

// startSSH starts the call's ssh, in a scope of its own when it is about to make the shared master at path. The path it
// returns is "" when the call shares nothing after all.
func startSSH(door *Door, path string, there, errf *os.File) (*exec.Cmd, string, error) {
	start := func(unit []string, path string) (*exec.Cmd, error) {
		argv := append(append(unit[:len(unit):len(unit)], sshPath), sshArgv(door, path)...)
		cmd := exec.Command(argv[0], argv[1:]...)
		cmd.Dir, cmd.Stdin, cmd.Stdout, cmd.Stderr = "/", there, there, errf
		cmd.Env = askingNobody()
		return cmd, cmd.Start()
	}
	if limit := doorSetting(door, "master_unit_s"); path != "" && limit > 0 && !masterUnitOff.Load() && !masterStands(path) {
		if unit := masterUnit(); unit != nil {
			made, err := start(unit, path)
			in, late := false, false
			if err == nil {
				in, late = inUnit(made.Process.Pid, unit[0], seconds(limit))
			}
			if in {
				return made, path, nil
			}
			if err == nil {
				made.Process.Kill()
				made.Wait()
			}
			errf.Truncate(0) // what the unit's command said is not ssh's
			errf.Seek(0, io.SeekStart)
			if late { // a manager in a reload answers no one for seconds: this call shares nothing, the next one asks again
				path = ""
			} else {
				masterUnitOff.Store(true)
			}
		}
	}
	cmd, err := start(nil, path)
	return cmd, path, err
}
