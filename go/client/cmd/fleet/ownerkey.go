package main

// An agent's shell never takes it. What tells them apart is what fleet already reads to tell a seat from a person; any one of
// these and nothing is taken:
//
// `fleet launch` never takes it either: a seat it starts proves with its own key (serveLaunch). And whatever verb he types, a
// program fleetd answers with an exec (a seat's harness, cliExec) never inherits it: ownerKeyTaken is dropped from that child's
// environment, so a seat started from his terminal proves with its own key or none, never his.

import (
	"os"
	"path/filepath"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/sock"
)

const ownerKeyFile = "owner-key.json"

// ownerKeyTaken is the key file ownerIdentity set as FLEETD_KEY_FILE for this process, or "".
var ownerKeyTaken string

// withoutOwnerKey is env less the FLEETD_KEY_FILE this process took as the owner's: a child it execs on fleetd's word is not him.
func withoutOwnerKey(env []string) []string {
	if ownerKeyTaken == "" {
		return env
	}
	kept := env[:0:0]
	for _, kv := range env {
		if kv != "FLEETD_KEY_FILE="+ownerKeyTaken && kv != "FLEET_KEY_SOURCE=owner" {
			kept = append(kept, kv)
		}
	}
	return kept
}

// agentMarks are the environment names that say a process is an agent's or a seat's.
var agentMarks = []string{"FLEET_CHAT_NAME", "CLAUDECODE", "CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID", "FLEET_SEAT_HARNESS",
	"FLEET_AGENT_HARNESS"}

// notAPersons is the fact that says this process is no person's terminal, or "".
func notAPersons(cgroup, global string, getenv func(string) string, terminal bool) string {
	if !terminal {
		return "it has no terminal"
	}
	for _, mark := range agentMarks {
		if getenv(mark) != "" {
			return mark + " is set, as in an agent's shell"
		}
	}
	if unitOf(cgroup) != "" || movedScopeOf(cgroup) != "" {
		return "a service runs it"
	}
	if place := seatPlace(cgroup); place != "" && (strings.HasPrefix(place, seatSlicePrefix) || len(placeSeats(global, place)) > 0) {
		return "it is a seat's place"
	}
	return ""
}

// ownerKey is the owner's key file for a process that is plainly his terminal, or "". cgroup is /proc/self/cgroup's text,
// global the fleet global dir (where seat places are recorded), stateRoot the front's state root, terminal whether stdin is one.
func ownerKey(cgroup, global, stateRoot string, getenv func(string) string, terminal bool) string {
	if getenv("FLEETD_KEY_FILE") != "" || stateRoot == "" || notAPersons(cgroup, global, getenv, terminal) != "" {
		return ""
	}
	path := filepath.Join(stateRoot, ownerKeyFile)
	if info, err := os.Lstat(path); err != nil || !info.Mode().IsRegular() {
		return ""
	}
	return path
}

// stdinTerminal: stdin is a terminal, and not the /dev/null an agent's harness hands a command.
func stdinTerminal() bool {
	st, err := os.Stdin.Stat()
	if err != nil || st.Mode()&os.ModeCharDevice == 0 {
		return false
	}
	null, err := os.Stat(os.DevNull)
	return err != nil || !os.SameFile(st, null)
}

// ownerIdentity gives the owner's terminal his own key before anything reads FLEETD_KEY_FILE. The front's state root is the
// socket's (FLEETD_SOCK when set, else the release table's), where fleetd minted the key.
func ownerIdentity(table *routeTable, product string, args []string) {
	if os.Getenv("FLEETD_KEY_FILE") != "" || product == "fleet" && len(args) > 0 && args[0] == "launch" {
		return
	}
	socket := os.Getenv("FLEETD_SOCK")
	if socket == "" {
		front, err := table.frontSocket()
		if err != nil {
			return
		}
		socket = front
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		return
	}
	raw, _ := os.ReadFile(selfCgroup)
	if key := ownerKey(string(raw), global, sock.StateRoot(socket), os.Getenv, stdinTerminal()); key != "" {
		os.Setenv("FLEETD_KEY_FILE", key)
		os.Setenv("FLEET_KEY_SOURCE", "owner")
		ownerKeyTaken = key
	}
}
