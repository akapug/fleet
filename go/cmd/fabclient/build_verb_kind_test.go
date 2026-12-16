package main

import (
	"fmt"
	"net"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

// TestBuildVerbSubmitsABuildJob: `fab build` sends kind BUILD, never the verb's CARGO_BUILD word, and with no
// command it is `cargo build` plus cargo's own flags (gen3 fabd/client.py:1966-1973). A gen3 fabd refuses
// CARGO_BUILD (INVALID: kind must be one of TEST, BUILD, LAND); a gen5 fabd books it as an unknown kind word.
func TestBuildVerbSubmitsABuildJob(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repoDir, tree := initGitBranchRepo(t, "feat/build-verb-kind")
	var mu sync.Mutex
	var submits []map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			submits = append(submits, req)
			idx := len(submits)
			mu.Unlock()
			return map[string]any{"ok": true, "job": fmt.Sprintf("job_build_%d", idx), "project_id": "demo", "state": "ACCEPTED"}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})
	common := []string{"--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--detach", "--quiet"}
	for _, c := range []struct {
		line       []string
		kind, argv string
	}{
		{append(append([]string{"build"}, common...), "--artifact", "out/*", "--", "make", "--target", "x"), "BUILD", "make --target x"},
		{append([]string{"build"}, common...), "BUILD", "cargo build"},
		{append(append([]string{"build"}, common...), "--release", "--features", "a b"), "BUILD", "cargo build --release --features a b"},
		{append(append([]string{"build", "--kind", "CUSTOM"}, common...), "--", "make"), "CUSTOM", "make"},
		{append(append([]string{"run"}, common...), "--", "make"), "BUILD", "make"},
	} {
		mu.Lock()
		before := len(submits)
		mu.Unlock()
		code, _, stderr := captureRun(c.line)
		mu.Lock()
		got := submits[before:]
		mu.Unlock()
		if code != 0 || len(got) != 1 {
			t.Fatalf("%v: exit=%d submits=%d stderr=%q", c.line, code, len(got), stderr)
		}
		var argv []string
		for _, w := range got[0]["argv"].([]any) {
			argv = append(argv, fabclient.Str(w))
		}
		if fabclient.Str(got[0]["kind"]) != c.kind || strings.Join(argv, " ") != c.argv {
			t.Fatalf("%v: kind=%v argv=%q, want kind=%s argv=%q", c.line, got[0]["kind"], argv, c.kind, c.argv)
		}
	}
	// A word left over beside an explicit command is no cargo flag: refused before any submit, as gen3 does.
	code, _, stderr := captureRun(append(append([]string{"build"}, common...), "--release", "--", "make"))
	if code == 0 || !strings.Contains(stderr, "--release") {
		t.Fatalf("leftover flag beside a command: exit=%d stderr=%q", code, stderr)
	}
}
