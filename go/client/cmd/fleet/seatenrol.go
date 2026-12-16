package main

// A seat gets its own key when it is added to the catalog and again at its first launch if it has none, through the enrol door
// (scripts/move_seat.py --enrol-only, which mints the seat's own key when none exists, enrols it with its declared role and proves
// session.whoami with it). Before this a key came only as a side effect of a deploy's move step, so a CLI seat added between
// deploys could not post at all (owner 11-12: "why cant muse and other cli seats have seat keys"). The door's own scheduled
// check (`--enrol-missing`, routes.json timers `seat_keys`) enrols any catalog seat these two miss.
//
// The door runs in this process's own login, as an operator runs it; its line goes to stderr, and a refusal never fails the add
// or the launch it rides: the seat is recorded or started either way, and the refusal says what is owed.

import (
	"os"
	"os/exec"
	"path/filepath"

	"github.com/akapug/fleet/client/internal/envhome"
)

// enrolDoorFile is the enrol door in a release.
const enrolDoorFile = "scripts/move_seat.py"

// enrolDoorPython runs it (the door's own interpreter word in each scheduled argv is `{python}`; a caller's PATH answers here).
const enrolDoorPython = "python3"

// enrolRun runs the door's words; a var so a test records the call instead.
var enrolRun = func(argv []string) {
	cmd := exec.Command(argv[0], argv[1:]...)
	cmd.Stdout, cmd.Stderr = os.Stderr, os.Stderr
	_ = cmd.Run()
}

// enrolArgv is the door's call for a seat with no key file of its own, or nil: a seat that has one, a release without the door,
// or a word that is no seat name.
func enrolArgv(release, global, seat string) []string {
	if release == "" || !launchSeatName.MatchString(seat) || ownKey(global, seat) != "" {
		return nil
	}
	door := filepath.Join(release, enrolDoorFile)
	if info, err := os.Stat(door); err != nil || !info.Mode().IsRegular() {
		return nil
	}
	return []string{enrolDoorPython, "-I", door, "--seat", seat, "--enrol-only", "--apply"}
}

// enrolSeat runs the enrol door for a seat with no key file of its own.
func enrolSeat(release, seat string) {
	global, err := envhome.GlobalDir()
	if err != nil {
		return
	}
	if argv := enrolArgv(release, global, seat); argv != nil {
		enrolRun(argv)
	}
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

// addedSeat is the seat a `fleet seat add` or `fleet seat launch` names, or "": its first word, unless the call only plans.
func addedSeat(args []string) string {
	if len(args) == 0 || planOnly(args) {
		return ""
	}
	return args[0]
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
	if seat := addedSeat(args); seat != "" {
		enrolSeat(call.release, seat)
	}
	return serveCLI("seat", "launch")(args, call)
}
