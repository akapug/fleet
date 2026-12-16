package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

func TestAChatCallReadsItsRouteCatalogOnce(t *testing.T) {
	tracer, err := exec.LookPath("strace")
	if err != nil {
		t.Skip("route-open cost probe needs strace")
	}
	estate, entry := plantPair(t, buildClient(t), movedTable())
	trace := filepath.Join(t.TempDir(), "opens")
	cmd := exec.Command(tracer, "-f", "-qq", "-e", "trace=openat", "-o", trace, "--", entry, "chat", "read", "--last", "3")
	cmd.Env = []string{"FLEET_HOME=" + estate, "PATH=/nonexistent"}
	out, err := cmd.CombinedOutput()
	// No live socket or key: the call must reach the native refusal, not old.
	if exit, ok := err.(*exec.ExitError); !ok || exit.ExitCode() != 2 {
		t.Fatalf("native refusal: %v\n%s", err, out)
	}
	raw, err := os.ReadFile(trace)
	if err != nil {
		t.Fatal(err)
	}
	catalog := filepath.Join(estate, "releases", testNew, routesProjection)
	if got := strings.Count(string(raw), "\""+catalog+"\""); got != 1 {
		t.Fatalf("chat opened its dispatch table %d times, want 1\n%s", got, raw)
	}
}

// TestAChatCallReadsTheProjectionNeverTheWholeTable is the cost's own guard: a call dispatches by
// routes-client.json and must not open routes.json at all, because that file is the prose and the dead
// tables (task/11906: 167,715 of chat pending's 172,929 bytes were this one read).
func TestAChatCallReadsTheProjectionNeverTheWholeTable(t *testing.T) {
	tracer, err := exec.LookPath("strace")
	if err != nil {
		t.Skip("route-open cost probe needs strace")
	}
	estate, entry := plantPair(t, buildClient(t), movedTable())
	release := filepath.Join(estate, "releases", testNew)
	whole := filepath.Join(release, routesFile)
	if _, err := os.Stat(whole); err != nil {
		t.Fatalf("the fixture release carries no %s: %v", routesFile, err)
	}
	trace := filepath.Join(t.TempDir(), "opens")
	cmd := exec.Command(tracer, "-f", "-qq", "-e", "trace=openat", "-o", trace, "--", entry, "chat", "read", "--last", "3")
	cmd.Env = []string{"FLEET_HOME=" + estate, "PATH=/nonexistent"}
	out, err := cmd.CombinedOutput()
	if exit, ok := err.(*exec.ExitError); !ok || exit.ExitCode() != 2 {
		t.Fatalf("native refusal: %v\n%s", err, out)
	}
	raw, err := os.ReadFile(trace)
	if err != nil {
		t.Fatal(err)
	}
	if got := strings.Count(string(raw), "\""+whole+"\""); got != 0 {
		t.Fatalf("a call opened the whole route table %d times, want 0: it must dispatch by %s\n%s",
			got, routesProjection, raw)
	}
}
