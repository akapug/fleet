package main

import (
	"os"

	"github.com/akapug/fleet/client/internal/sock"
)

const labUsage = "usage: lab eval status --campaign NAME [--json]\n       lab eval reviewer-month status --campaign NAME [--json]\nRead an existing campaign seal; no model or provider calls."

// runLabEval reuses fleetd's authenticated socket and rendered-answer contract.
// The resident owns the grammar and existing evalrun seal, never this client.
func runLabEval(args []string) {
	sockPath, timeoutMs, keyFile, tail := sock.SplitClientFlags(args)
	data := chatCall(*sockPath, chatKeyPath(*keyFile), *timeoutMs,
		"eval.cmd", map[string]any{"args": tail}, true)
	chatPrint(data)
	os.Exit(data.RC)
}
