package main

import (
	"fmt"
	"os"
)

func serveFire(args []string, call routeCall) routeOutcome {
	if len(args) == 1 && (args[0] == "--help" || args[0] == "-h") {
		fmt.Println("usage: fleet fire list [WORDS...]   (only list is served; see fleet fire list --help)")
		return routeOutcome{served: true, exit: 0}
	}
	if len(args) == 0 || args[0] != "list" {
		return fireNotServed(args)
	}
	if fireListHelp(args[1:]) {
		fmt.Println("usage: fleet fire list [WORDS...]   (the fire home's list, served by fleetd; other fleet fire subcommands are not served)")
		return routeOutcome{served: true, exit: 0}
	}
	words := append([]string{"fire"}, args...)
	socket := call.socket
	if explicit := os.Getenv("FLEETD_SOCK"); explicit != "" {
		socket = explicit
	}
	answer, err := cliCall(socket, words, false)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleet fire list:", err)
		return routeOutcome{served: true, exit: 2}
	}
	if answer.NotMoved || answer.Exec != nil {
		fmt.Fprintln(os.Stderr, "fleet fire list: invalid listing response")
		return routeOutcome{served: true, exit: 2}
	}
	return routeOutcome{served: true, exit: cliFinish(answer)}
}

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
