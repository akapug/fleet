package main

import (
	"context"
	"encoding/json"
	"os"
	"os/exec"
	"os/user"
	"path/filepath"
	"runtime"
	"strings"
	"time"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/fabsettings"
	"github.com/akapug/fleet/client/internal/sock"
)

// frontUnit is the login service of the server, as the setting release.follow.front_unit names it.
func frontUnit(global string) string {
	const key = "release.follow.front_unit"
	raw, set := readHookFlat(global)[key]
	if !set {
		entry, err := fabsettings.CatalogEntry(filepath.Join(filepath.Dir(ownFolder()), "fleetd", "defaults.json"), key)
		if err != nil {
			return ""
		}
		var law struct{ Default json.RawMessage }
		_ = json.Unmarshal(entry, &law)
		raw = law.Default
	}
	var unit string
	_ = json.Unmarshal(raw, &unit)
	return unit
}

// ownFolder is the bin folder of the release this program is of.
func ownFolder() string {
	exe, err := os.Executable()
	if err != nil {
		return ""
	}
	if real, err := filepath.EvalSymlinks(exe); err == nil {
		exe = real
	}
	return filepath.Dir(exe)
}

func init() { sock.WhoStarts = serverIsDown }

// serverIsDown tells a server that nobody runs from one between two versions, which is worth a wait. nil: a process of it is
// there, or the login service is on it. Off Linux nothing starts a server by itself, so there none is waited for.
func serverIsDown(socket string) *sock.ServerDown {
	if sock.HasProcess(socket) {
		return nil
	}
	down := &sock.ServerDown{Stopped: sock.StoppedAt(socket), Person: landShellIsNoPersons() == ""}
	root := sock.StateRoot(socket)
	// The service is that of the account's own home; a server of another home is none of its business.
	me, err := user.Current()
	if err == nil && runtime.GOOS == "linux" && root == filepath.Join(me.HomeDir, ".fleet", "_global", "fleetd-front") {
		unit := frontUnit(filepath.Dir(root))
		ctx, cancel := context.WithTimeout(context.Background(), 3*time.Second)
		defer cancel()
		said, err := exec.CommandContext(ctx, "systemctl", "--user", "show", "-p", "LoadState,ActiveState,Job", "--", unit).Output()
		if ctx.Err() != nil {
			return nil // it may be on it
		}
		if err == nil && unit != "" && strings.Contains(string(said), "LoadState=loaded\n") {
			idle := strings.Contains(string(said), "ActiveState=inactive\n") || strings.Contains(string(said), "ActiveState=failed\n")
			// A restart is a job of the service manager from the stop to the start.
			for _, line := range strings.Split(string(said), "\n") {
				if job, ok := strings.CutPrefix(line, "Job="); ok && job != "" && job != "0" {
					idle = false
				}
			}
			if !idle {
				return nil
			}
			if strings.Contains(string(said), "ActiveState=failed\n") {
				down.Stopped = time.Time{} // a stop that was asked for leaves the unit inactive
			}
			down.Start = "systemctl --user start " + unit
			return down
		}
	}
	down.Start = serverCommand(root) + ", in a terminal of its own"
	return down
}

// serverCommand starts the server of this installation from a shell like this one.
func serverCommand(root string) string {
	command := "fleetd"
	if _, err := exec.LookPath(command); err != nil {
		command = shellWord(filepath.Join(ownFolder(), "fleetd"))
	}
	if global, err := envhome.GlobalDir(); err == nil && root != filepath.Join(global, "fleetd-front") && os.Getenv("FLEETD_STATE_ROOT") != root {
		command = "FLEETD_STATE_ROOT=" + shellWord(root) + " " + command
	}
	return command
}

func shellWord(word string) string {
	if strings.IndexFunc(word, func(r rune) bool {
		return !(r >= 'a' && r <= 'z' || r >= 'A' && r <= 'Z' || r >= '0' && r <= '9' || strings.ContainsRune("/._-+", r))
	}) < 0 {
		return word
	}
	return "'" + strings.ReplaceAll(word, "'", `'\''`) + "'"
}
