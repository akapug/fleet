package main

import (
	"fmt"
	"os"
)

// gateGone is all `fab gate` answers, whatever follows it: the old whole gate is gone.
const gateGone = "fab gate is gone. One whole run: fab test --docker --repo DIR -- bash scripts/gate.sh (the script your gate.json names). To land: fleet land enter."

func serveGateGone(_ []string, _ routeCall) routeOutcome {
	fmt.Fprintln(os.Stderr, gateGone)
	return routeOutcome{served: true, exit: 2}
}
