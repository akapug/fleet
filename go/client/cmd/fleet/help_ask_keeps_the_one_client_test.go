package main

import (
	"path/filepath"
	"testing"
)

// The rule is not new; the two-client picker held it (computeCompiled in currentcompute.go: a help ask on a compiled
// compute verb returned bin/fabc-client first, whatever else the line carried). The one-client rewrite dropped it with
// the file, leaving computeClient to answer the bare clientpick questions, and two calls moved off the one client:
//
//	fab test --input d --help        -> bin/fabc (the Python shim, which has no --input)
//	fab capacity --min-core-speed 1  -> bin/fabc-client (which does not serve --min-core-speed)
//
// A help ask must never leave the one client; a non-help call still may.
func TestComputeHelpAsksKeepTheOneClient(t *testing.T) {
	release := computeRelease(t)
	client := filepath.Join(release, "bin", "fabc-client")
	for _, line := range [][]string{
		{"test", "--input", "d", "--help"},
		{"test", "--hub-port=1", "--help"},
		{"run", "--state", "s", "--help"},
		{"capacity", "--min-core-speed", "1", "--help"},
		{"status", "--window-min", "30", "--help"},
		{"job", "--limit", "2", "--help"},
		{"artifacts", "--min-core-speed", "1", "-h"},
	} {
		binary, argv, _, refusal, ok := computeDirect(release, line, nil)
		if !ok || refusal != "" || binary != client {
			t.Fatalf("fab %v: binary %q ok %v refusal %q; want %q", line, binary, ok, refusal, client)
		}
		// The line is handed on whole: a help ask asks with its own words.
		if len(argv) != len(line)+1 {
			t.Fatalf("fab %v: argv %v", line, argv[1:])
		}
		for i, want := range line {
			if got := argv[i+1]; got != want {
				t.Fatalf("fab %v: argv %v", line, argv[1:])
			}
		}
	}
	// The environment never moves a help ask off the one client.
	if binary, _, _, _, _ := computeDirect(release, []string{"test", "--help"}, []string{"FAB_MIN_CORE_SPEED=2"}); binary != client {
		t.Fatalf("FAB_MIN_CORE_SPEED moved a help ask off the one client: %q", binary)
	}
	if binary, _, _, _, ok := computeDirect(release, []string{"test", "--input", "d"}, []string{"FABD_SOCKET=/s"}); !ok || binary != client {
		t.Fatalf("fab test --input d: binary %q ok %v; want the one client %q", binary, ok, client)
	}
}
