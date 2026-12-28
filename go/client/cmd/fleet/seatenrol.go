package main

// The pass runs in this process's own login, as an operator runs it; its line goes to stderr, and a refusal never fails the add
// or the start it rides: the seat is recorded or started either way. A pass that refused says what is owed in its own line; one
// that could not run, or died, is followed by this client's line that says it and names the command.

import (
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/ownkey"
)

// enrolDoorFile is the enrol door in a release.
const enrolDoorFile = "bin/fleetd"

// enrolRun runs the door's words, its answer on stderr; a var so a test records the call instead.
var enrolRun = func(argv []string) error {
	cmd := exec.Command(argv[0], argv[1:]...)
	cmd.Stdout, cmd.Stderr = os.Stderr, os.Stderr
	return cmd.Run()
}

// enrolArgv is the door's call for a seat with no key file of its own: nil for a seat that has one or a word that is no seat name,
// and its words headed by a bare `fleetd` beside an error when the release has no door to run.
func enrolArgv(release, global, seat string) ([]string, error) {
	if !ownkey.SeatName.MatchString(seat) || ownkey.Of(global, seat) != "" {
		return nil, nil
	}
	words := []string{"tick", "seat_keys", "--seat", seat, "--enrol-only", "--apply"}
	door := filepath.Join(release, enrolDoorFile)
	if info, err := os.Stat(door); release == "" || err != nil || !info.Mode().IsRegular() {
		return append([]string{"fleetd"}, words...), fmt.Errorf("this release has no %s to make it with", enrolDoorFile)
	}
	return append([]string{door}, words...), nil
}

// enrolSeat runs the enrol door for a seat with no key file of its own, and says what is owed when it made none.
func enrolSeat(release, seat string) {
	global, err := envhome.GlobalDir()
	if err != nil {
		return // no fleet home, so no front either: the verb this rides says that itself
	}
	argv, err := enrolArgv(release, global, seat)
	if argv == nil {
		return
	}
	if err == nil {
		var exit *exec.ExitError
		if err = enrolRun(argv); err == nil || errors.As(err, &exit) && exit.ExitCode() == 1 {
			return // exit 1 is a refusal, whose own line says why and what is owed
		}
		err = fmt.Errorf("the key pass did not finish: %w", err)
	}
	fmt.Fprintf(os.Stderr, "fleet: %s's own key is owed (%v): run `%s`, or the seat_keys timer tries again on its next pass\n",
		seat, err, strings.Join(argv, " "))
}

// planOnly: the call asks help, a dry run or a printed plan (before any `--`), so nothing is started or recorded.
func planOnly(args []string) bool {
	if asksHelp(args) {
		return true
	}
	for _, arg := range args {
		if arg == "--" {
			break
		}
		if arg == "--dry-run" || arg == "--print" {
			return true
		}
	}
	return false
}

// seatSwitches are the flags of `fleet seat add`, `spawn` and `launch` that take no value (fleetd-seats duty/enrolment.rs
// scan_add, duty/start.rs seat_start_verb); every other flag's next word is its value.
var seatSwitches = map[string]bool{"--replace": true, "--mint-proxy": true, "--no-first-turn": true, "--dry-run": true, "--print": true}

// addedSeat is the seat a `fleet seat add`, `spawn` or `launch` names, wherever its flags stand, or "" when it names none or the
// call only plans.
func addedSeat(args []string) string {
	if planOnly(args) {
		return ""
	}
	for i := 0; i < len(args) && args[i] != "--"; i++ {
		if !strings.HasPrefix(args[i], "-") {
			return args[i]
		}
		if !seatSwitches[args[i]] {
			i++
		}
	}
	return ""
}

// serveSeatAdd is `fleet seat add`: fleetd records the seat, then the seat gets its own key.
func serveSeatAdd(args []string, call routeCall) routeOutcome {
	out := serveCLI("seat", "add")(args, call)
	if seat := addedSeat(args); out.served && out.exit == 0 && seat != "" {
		enrolSeat(call.release, seat)
	}
	return out
}

// serveSeatLaunch is `fleet seat launch <seat>`: a seat with no key of its own gets one before fleetd starts it.
func serveSeatLaunch(args []string, call routeCall) routeOutcome {
	if seat := addedSeat(args); call.beforeReady == nil && seat != "" {
		enrolSeat(call.release, seat)
	}
	return serveCLI("seat", "launch")(args, call)
}

// serveSeatSpawn is `fleet seat spawn <seat>`: a seat with no key of its own gets one before fleetd starts it. fleetd refuses to
// spawn a seat that runs no fleet hook while it has none.
func serveSeatSpawn(args []string, call routeCall) routeOutcome {
	if seat := addedSeat(args); call.beforeReady == nil && seat != "" {
		enrolSeat(call.release, seat)
	}
	return serveCLI("seat", "spawn")(args, call)
}
