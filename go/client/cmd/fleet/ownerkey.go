package main

// The owner's own key in his own terminal (owner 11-24, locked out of `fleet seat resume`: "shouldn't the owner get a master
// key as soon as fleet installs"). fleetd mints it at its first start, beside the admin's in its state root, and enrols it as a
// seatless person under the owner's name (fleetd/seatauth.py ensure_owner), so what it signs reads as his. Here a process that
// is plainly his terminal takes it as FLEETD_KEY_FILE when it names no key of its own, after a unit's (unitkey.go) and a seat's
// (seatplace.go) have had their turn. No shell line sets it: an exported variable would ride into every agent he starts by hand.
//
// An agent's shell never takes it. What tells them apart is what fleet already reads to tell a seat from a person; any one of
// these and nothing is taken:
//
//   - FLEET_CHAT_NAME, set on every seat a harness starts (fleetd/seats/harnesses.py OWNED), or by seatplace.go from a recorded pane;
//   - a unit's cgroup (unitkey.go), a seat's agents-* slice, or a pane some seat recorded as its place (seatplace.go);
//   - the marks an agent harness sets on every shell it runs: CLAUDECODE and CLAUDE_CODE_SESSION_ID (Claude Code, the marks
//     fleetd/hooks/judge.py reads), CODEX_THREAD_ID (codex-rs core exec_env.rs), FLEET_SEAT_HARNESS and FLEET_AGENT_HARNESS;
//   - no terminal on stdin: an agent's tool shell reads a pipe, a socket or /dev/null.
//
// `fleet launch` never takes it either: a seat it starts proves with its own key (serveLaunch). And whatever verb he types, a
// program fleetd answers with an exec (a seat's harness, cliExec) never inherits it: ownerKeyTaken is dropped from that child's
// environment, so a seat started from his terminal proves with its own key or none, never his.
//
// As with every key on one login this is an accident guard, not a wall (fleetd/seatauth.py): a process that names the file in
// FLEETD_KEY_FILE proves with it. What changes is the default: his terminal is no longer locked out, and no agent is handed
// his authority by inheritance.

import (
	"os"
	"path/filepath"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/sock"
)

// ownerKeyFile is fleetd/seatclient.py OWNER_KEY_FILE, in the front's state root.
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

// ownerKey is the owner's key file for a process that is plainly his terminal, or "". cgroup is /proc/self/cgroup's text,
// global the fleet global dir (where seat places are recorded), stateRoot the front's state root, terminal whether stdin is one.
func ownerKey(cgroup, global, stateRoot string, getenv func(string) string, terminal bool) string {
	if getenv("FLEETD_KEY_FILE") != "" || !terminal || stateRoot == "" {
		return ""
	}
	for _, mark := range agentMarks {
		if getenv(mark) != "" {
			return ""
		}
	}
	if unitOf(cgroup) != "" {
		return ""
	}
	if place := seatPlace(cgroup); place != "" && (strings.HasPrefix(place, seatSlicePrefix) || len(placeSeats(global, place)) > 0) {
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
		os.Setenv("FLEET_KEY_SOURCE", "owner") // the key's source, for the daemon's actor record (task/12912)
		ownerKeyTaken = key
	}
}
