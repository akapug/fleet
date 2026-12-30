package main

// fleet land's help page and exit line, answered without the front. Every other word is the service's.

import (
	"fmt"
	"os"
	"strings"
)

// The exit codes of fleet land.
const (
	landOK      = 0
	landRefused = 1
	landUsageRC = 2
)

// landUsageText is what a help ask of fleet land prints, every %s the spelling: the words the service answers
// (fleetd-gates land/duty.rs USAGE).
const landUsageText = "usage: %s where SHA|LANE...   (is it on main, live, taken out, tested)\n" +
	"       %s enter [--request N] [--because REASON]\n" +
	"       %s undo NAME WHY\n" +
	"       %s read SHA [WORDS | --fix COMMIT WHY | --no [--not-live] WHY]\n" +
	"       %s yes SHA\n" +
	"       %s unread\n" +
	"       %s heads\n" +
	"       %s may [FOLDER]\n" +
	"       %s danger PROJECT.json PATH...\n" +
	"       %s out REPO.json CHANGE [LOG]\n" +
	"       %s meter [--json] [--repo DIR]\n" +
	"       %s lease pass|release ...\n" +
	"       %s export-check [COMMIT [WAIT_S]] [--base SHA] [--checked | --part=graph]\n" +
	"Says where a change stands (`where`), puts committed work on main (`enter`), takes a landing out (`undo`), records or holds cross-family reads (`read`, `yes`, `unread`), checks permissions or risk (`may`, `danger`, `out`), or runs the land pass (`meter`). `fleet q lands` counts landings."

// landFabUsage is `fab land`'s own page.
const landFabUsage = "fab land --tip is gone: use `fleet land enter`, and `fleet land undo NAME WHY` takes a landing out again."

// serveLand answers a help ask, and refuses every other word by name (landNotServed).
func serveLand(args []string, call routeCall) routeOutcome {
	if (call.verb != "fleet land" && call.verb != "fab land") || !landHelpWord(args) {
		return landNotServed(args, call)
	}
	fmt.Println(landUsage(call.verb))
	return routeOutcome{served: true, exit: landOK}
}

var (
	landFabdSubs  = []string{"status", "resume", "log"}
	landFabdFlags = []string{"--tip", "--ref"}
	landFabdBound = []string{"FABD_CLIENT_ROOT", "FABD_SOCKET"}
)

func landIn(list []string, word string) bool {
	for _, w := range list {
		if w == word {
			return true
		}
	}
	return false
}

func landHelpWord(args []string) bool {
	return len(args) > 0 && (args[0] == "-h" || args[0] == "--help" || args[0] == "help")
}

func landUsage(spelling string) string {
	if spelling == "fab land" {
		return landFabUsage
	}
	return strings.ReplaceAll(landUsageText, "%s", spelling)
}

func landAnnounceExit(rc int, spelling string) {
	if rc == 0 {
		return
	}
	why := "this run did not succeed"
	switch rc {
	case landUsageRC:
		why = "USAGE, nothing ran"
	case landRefused:
		why = "REFUSED, this run did not land"
	}
	fmt.Fprintf(os.Stderr, "%s: exit status %d (%s). A piped reader (`fleet land ... | tail`, or a background task's log tailed "+
		"after it) sees the pipeline's own status 0, not this one: read THIS line, never a pipe's exit code\n", spelling, rc, why)
}

func landFabd(argv []string, getenv func(string) string) bool {
	if len(argv) > 0 && landIn(landFabdSubs, argv[0]) {
		return true
	}
	for _, a := range argv {
		if name, _, _ := strings.Cut(a, "="); landIn(landFabdFlags, name) {
			return true
		}
	}
	if landIn(argv, "--via-fabd") {
		return false
	}
	for _, name := range landFabdBound {
		if getenv(name) != "" {
			return true
		}
	}
	return false
}
