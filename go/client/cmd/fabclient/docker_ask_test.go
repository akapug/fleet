package fabclient

import (
	"net"
	"path/filepath"
	"sync"
	"testing"
)

// TestDockerFlagIsTheJobDockerAsk: `fab test --docker` is the ask the fabd reads as the submit key "docker"
// (rust/crates/fleetd-fab/src/server.rs resolve_and_authorize_sandbox_caps). Before it no client sent the key at
// all, so a docker build ran without /var/run/docker.sock (job_384cc40498c9); the fabd admits the ask only for a
// principal holding the explicit grant job.docker, which `*` does not carry. The flag sends the field and only the
// field: a job that does not ask carries no docker, whatever its principal holds.
func TestDockerFlagIsTheJobDockerAsk(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repoDir, tree := initGitBranchRepo(t, "feat/docker-ask")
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
			mu.Unlock()
			return map[string]any{"ok": true, "job": "job_docker", "project_id": "demo", "state": "ACCEPTED"}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": req["op"]}, true
		}
	})
	common := []string{"--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--detach", "--quiet"}
	for _, c := range []struct {
		line []string
		want any // the submit's "docker" field: nil when the job must carry none
	}{
		{append(append([]string{"test"}, common...), "--docker", "--", "true"), true},
		{append(append([]string{"build"}, common...), "--docker", "--", "make"), true},
		{append(append([]string{"test"}, common...), "--", "true"), nil},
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
		v, ok := got[0]["docker"]
		if c.want == nil {
			if ok {
				t.Fatalf("%v: a job that does not ask carried docker=%v", c.line, v)
			}
			continue
		}
		if !ok || v != c.want {
			t.Fatalf("%v: docker=%v (present=%v), want %v", c.line, v, ok, c.want)
		}
	}
	// --docker is a boolean flag: a value after it is refused here, never read as the job's.
	code, _, stderr := captureRun(append(append([]string{"test"}, common...), "--docker=yes", "--", "true"))
	if code == 0 {
		t.Fatalf("--docker=yes must be refused, not read: stderr=%q", stderr)
	}
}
