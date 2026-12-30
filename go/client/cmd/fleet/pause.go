package main

import (
	"fmt"
	"os"
	"strconv"
	"strings"

	"github.com/akapug/fleet/client/internal/sock"
)

// runPause sends the grammar-owned tail to fleetd; no daemon refusal text
// or pause policy lives in this client.
func runPause(args []string) {
	// Reuse settings' anywhere-in-argv transport splitter, not chatScan,
	// which stops scanning at the first positional word ("list").
	if err := validatePauseTransport(args); err != nil {
		fmt.Fprintln(os.Stderr, "fleet pause:", err)
		os.Exit(2)
	}
	sockPath, timeoutMs, keyFile, tail := sock.SplitClientFlags(args)
	data := chatCall(*sockPath, chatKeyPath(*keyFile), *timeoutMs,
		"pause.cmd", map[string]any{"args": tail}, false)
	chatPrint(data)
	os.Exit(data.RC)
}

// The shared splitter is deliberately permissive, so validate transport
// arguments here before it strips them from this command's grammar.
func validatePauseTransport(args []string) error {
	for i := 0; i < len(args); i++ {
		name, value, inline := strings.Cut(args[i], "=")
		if name != "--sock" && name != "--key-file" && name != "--timeout" {
			continue
		}
		if !inline {
			if i+1 >= len(args) || strings.HasPrefix(args[i+1], "-") {
				return fmt.Errorf("%s wants a value", name)
			}
			i++
			value = args[i]
		}
		if value == "" {
			return fmt.Errorf("%s wants a value", name)
		}
		if name == "--timeout" {
			n, err := strconv.Atoi(value)
			if err != nil || n <= 0 {
				return fmt.Errorf("--timeout wants positive milliseconds")
			}
		}
	}
	return nil
}
