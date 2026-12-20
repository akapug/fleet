package main

import (
	"fmt"
	"os"
)

func serveGateService(args []string, call routeCall) routeOutcome {
	if gateReadsLedger(args) {
		words := append([]string{"gate"}, args...)
		execFabc(call.release, words[1:], words)
		return routeOutcome{served: true, exit: 1}
	}
	socket := call.socket
	if explicit := os.Getenv("FLEETD_SOCK"); explicit != "" {
		socket = explicit
	}
	answer, err := landServiceCall(socket, append([]string{"gate"}, args...))
	if err != nil {
		fmt.Fprintf(os.Stderr, "fab gate: the front's answer did not arrive: %v; what this gate did is UNKNOWN here: `fab gate reconcile` imports a finished job's receipt\n", err)
		return routeOutcome{served: true, exit: 1}
	}
	if answer.NotMoved || answer.Exec != nil {
		fmt.Fprintln(os.Stderr, "fab gate: the front sent an answer that is not a gate's")
		return routeOutcome{served: true, exit: 1}
	}
	return routeOutcome{served: true, exit: cliFinish(answer)}
}

// gateReadsLedger: the words the compiled client answers from the ledger alone (fab gate list, fab gate show, and their
// help), never the front.
func gateReadsLedger(args []string) bool {
	return len(args) > 0 && (args[0] == "list" || args[0] == "show")
}
