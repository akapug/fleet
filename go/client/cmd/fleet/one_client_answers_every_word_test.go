package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

//	--isolated-toolchain, --steps, --only, --min-core-speed, --patch, --fab-source, --isolated-limits,
//	--isolated-sockets and the --gate-* words; cmd/fabclient/replay.go serves --again and --state; and
//	cmd/fabclient/main.go reads FAB_MIN_CORE_SPEED itself). So the picker's lists named a client that no longer ships.
func TestEveryWordEitherClientKnewStaysWithTheOneClient(t *testing.T) {
	release := computeRelease(t)
	client := filepath.Join(release, "bin", "fabc-client")
	shim := filepath.Join(release, "bin", "fabc")
	// Every word clientpick.py's NATIVE_OPTIONS and PYTHON_WORDS named.
	for _, line := range [][]string{
		{"test", "--input", "d"},
		{"test", "--input-follow-outside", "d"},
		{"test", "--artifact", "a"},
		{"run", "--patch", "p.diff"},
		{"job", "--state", "s"},
		{"test", "--again", "job_ab"},
		{"test", "--steps", "3"},
		{"test", "--only", "x"},
		{"test", "--min-core-speed", "1"},
		{"test", "--isolated-limits", "1"},
		{"test", "--isolated-toolchain", "t"},
		{"test", "--isolated-sockets", "1"},
		{"test", "--hub-port=1"},
		{"test", "--fab-source", "s"},
		{"test", "--fab-source-repo", "r"},
		{"test", "--fab-source-commit", "c"},
		{"test", "--fab-source-tree", "t"},
		{"test", "--gate-authority", "a"},
		{"test", "--gate-request-key", "k"},
		{"test", "--gate-expected-tree", "t"},
		{"test", "--gate-identity-json", "{}"},
		{"test", "--gate-queue-s", "1"},
		{"test", "--gate-execution-s", "1"},
		{"test", "--gate-label", "l"},
		{"test", "--gate-class", "c"},
	} {
		binary, _, _, refusal, ok := computeDirect(release, line, []string{"FABD_SOCKET=/s"})
		if !ok || refusal != "" {
			t.Fatalf("fab %v: ok %v refusal %q; want the one client", line, ok, refusal)
		}
		if binary != client {
			t.Fatalf("fab %v: binary %q; want %q (bin/fabc is not shipped by any release)", line, binary, client)
		}
		if binary == shim {
			t.Fatalf("fab %v: ran %s, which no release carries", line, shim)
		}
	}
	// FAB_MIN_CORE_SPEED: the one client reads it itself, so the environment moves a call nowhere.
	if binary, _, _, _, ok := computeDirect(release, []string{"test"}, []string{"FABD_SOCKET=/s", "FAB_MIN_CORE_SPEED=0.5"}); !ok || binary != client {
		t.Fatalf("FAB_MIN_CORE_SPEED: binary %q ok %v; want %q", binary, ok, client)
	}
	// And every verb the picker's COMPILED_VERBS left out: the one client answers it, or refuses it by its own page.
	// It never leaves the release for a second program.
	for _, verb := range []string{"ci", "derive", "cell", "modules", "testset", "compose", "maint", "node", "book", "gc",
		"input", "wake", "sleep", "down", "up", "want", "trunk", "pr", "catalog", "storage-matrix", "scratch", "release",
		"mirror", "src", "task", "work", "settings"} {
		binary, _, _, _, ok := computeDirect(release, []string{verb}, []string{"FABD_SOCKET=/s"})
		if !ok || binary != client {
			t.Fatalf("fab %s: binary %q ok %v; want %q", verb, binary, ok, client)
		}
	}
}

// TestAClientTheReleaseCarriesNoneIsARefusalNotAMissingBinary is the other half of the last clause: with no executable
// bin/fabc-client there is nothing to run, and the front says so by name instead of execing a path the release does
// not carry (the old code execed bin/fabc and failed with "no such file or directory").
func TestAClientTheReleaseCarriesNoneIsARefusalNotAMissingBinary(t *testing.T) {
	release := computeRelease(t)
	if err := os.Remove(filepath.Join(release, "bin", "fabc-client")); err != nil {
		t.Fatal(err)
	}
	for _, line := range [][]string{{"test", "--input", "d"}, {"test", "--help"}, {"test"}} {
		binary, _, _, refusal, ok := computeDirect(release, line, []string{"FABD_SOCKET=/s"})
		if !ok {
			t.Fatalf("fab %v: went to the hop; the one thing missing is the client itself", line)
		}
		if binary != "" {
			t.Fatalf("fab %v: binary %q with no client to run", line, binary)
		}
		if !strings.Contains(refusal, "bin/fabc-client") {
			t.Fatalf("fab %v: refusal %q; want it to name bin/fabc-client", line, refusal)
		}
	}
}
