package main

import (
	"net"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

// danger: refusal: --isolated-limits is not served, so the refusal names what bounds a job instead, read from the
// engine, not guessed. The help no longer offers it as a served flag (it rides the "Not served, and refused by name"
// list in cmd/fabc/nodes.go), and the refusal says what does bound a job: dispatch.unasked_max_cores cores, the
// node's job_memory_gb_max memory, and job.tasks_max task count (0: no bound). Nothing is submitted.
func TestIsolatedLimitsRefusalNamesWhatBoundsAJob(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repoDir, tree := initGitBranchRepo(t, "feat/isolated-limits")
	var mu sync.Mutex
	submits := 0
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": tree}, true
		case "job.submit":
			mu.Lock()
			submits++
			mu.Unlock()
			return map[string]any{"ok": true, "job": "job_limits", "project_id": "demo", "state": "ACCEPTED"}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": "x"}, true
		}
	})
	common := []string{"--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--detach", "--quiet"}
	// --isolated-limits is refused by name before its values are read, so one value is enough to trip the refusal.
	code, _, stderr := captureRun(append(append([]string{"test"}, common...), "--isolated-limits", "2000000000", "--", "true"))
	if code != 1 {
		t.Fatalf("exit=%d want 1: %q", code, stderr)
	}
	mu.Lock()
	got := submits
	mu.Unlock()
	if got != 0 {
		t.Fatalf("submits=%d, want 0: nothing was submitted", got)
	}
	for _, want := range []string{"not served", "dispatch.unasked_max_cores", "job_memory_gb_max", "job.tasks_max"} {
		if !strings.Contains(stderr, want) {
			t.Fatalf("refusal does not say %q: %q", want, stderr)
		}
	}
}
