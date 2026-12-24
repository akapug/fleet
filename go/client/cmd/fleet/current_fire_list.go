package main

import (
	"fmt"
	"os"
)

// list and stops are read by the front; stop and lift come back as an exec of
// its own `fleetd fire`, which this process becomes: whether a person sits at
// this terminal, and whether a trajectory started this process, are facts of
// the caller's process and never the front's. Every other word is refused.
func serveFire(args []string, call routeCall) routeOutcome {
	if len(args) == 1 && (args[0] == "--help" || args[0] == "-h") {
		fmt.Println(fireUsage)
		return routeOutcome{served: true, exit: 0}
	}
	stops := len(args) > 0 && (args[0] == "stops" || args[0] == "stop" || args[0] == "lift")
	if len(args) == 0 || (args[0] != "list" && !stops) {
		return fireNotServed(args)
	}
	if stops && asksHelp(args[1:]) {
		fmt.Println(fireUsage)
		return routeOutcome{served: true, exit: 0}
	}
	if !stops && fireListHelp(args[1:]) {
		fmt.Println("usage: fleet fire list [WORDS...]   (the fire home's list, served by fleetd)")
		return routeOutcome{served: true, exit: 0}
	}
	words := append([]string{"fire"}, args...)
	socket := call.socket
	if explicit := os.Getenv("FLEETD_SOCK"); explicit != "" {
		socket = explicit
	}
	answer, err := cliCall(socket, words, false)
	if err != nil {
		fmt.Fprintf(os.Stderr, "fleet fire %s: %v\n", args[0], err)
		return routeOutcome{served: true, exit: 2}
	}
	if answer.NotMoved || (answer.Exec != nil && args[0] != "stop" && args[0] != "lift") {
		fmt.Fprintf(os.Stderr, "fleet fire %s: invalid response\n", args[0])
		return routeOutcome{served: true, exit: 2}
	}
	return routeOutcome{served: true, exit: cliFinish(answer)}
}

// fireUsage is every fleet fire word the front serves.
const fireUsage = `usage: fleet fire list [WORDS...]   (see fleet fire list --help)
       fleet fire stops
       fleet fire stop ID | --tree ID | --all [--by WHO] [--why TEXT]   (--all: a person, at a terminal)
       fleet fire lift STOP --by NAME [--why TEXT]   (a person, at a terminal)`

// argparse recognizes unambiguous long-help prefixes. Only exact tokens
// before the terminator can choose the local script; an option value cannot.
func fireListHelp(args []string) bool {
	for _, arg := range args {
		switch arg {
		case "--":
			return false
		case "-h", "--h", "--he", "--hel", "--help":
			return true
		}
	}
	return false
}
