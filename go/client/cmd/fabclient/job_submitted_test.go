package main

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

// danger: reached-people: the job number is written AND flushed the moment it is known, before any wait. A job the shell
// moved to the background must leave its id in the output file at once, not after the wait (it once sat at 0 bytes for
// 13 minutes while three waits read nothing). This drives a job that never ends — job.wait blocks — and asserts the id
// reaches stderr within a second, before the wait could return. The test never waits for run() to finish: the submitted
// line is proved by arriving while the wait is still blocked.
func TestJobSubmittedLineBeforeAnyWait(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repoDir, tree := initGitBranchRepo(t, "feat/submitted-line")
	const jobID = "job_neverends000000000000"
	release := make(chan struct{})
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
			return map[string]any{"ok": true, "job": jobID, "project_id": "demo", "state": "ACCEPTED",
				"receipt": `{"outcome":"ok","receipt_id":"r1","commit_seq":1}`}, true
		case "job.wait":
			<-release // the job never ends: block until the test releases it
			return nil, false
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": "x"}, true
		}
	})

	// Run the client in a goroutine with stderr piped, so a blocked job.wait does not hang the test.
	origErr := os.Stderr
	rErr, wErr, _ := os.Pipe()
	os.Stderr = wErr
	go func() {
		run([]string{"test", "--client-root", rootDir, "--repo", repoDir, "--no-snapshot", "--", "true"})
	}()

	// Read stderr until the job id appears; it must arrive while job.wait is still blocked.
	found := make(chan string, 1)
	go func() {
		buf := make([]byte, 4096)
		var acc strings.Builder
		for {
			n, err := rErr.Read(buf)
			if n > 0 {
				acc.Write(buf[:n])
				if strings.Contains(acc.String(), jobID) {
					found <- acc.String()
					return
				}
			}
			if err != nil {
				found <- acc.String()
				return
			}
		}
	}()

	var got string
	select {
	case got = <-found:
	case <-time.After(2 * time.Second):
		t.Fatalf("job id not in stderr within 2s; the submitted line was not flushed before the wait")
	}
	// Release the blocked wait so the goroutine can finish; do not wait for it (the job never ends).
	close(release)
	os.Stderr = origErr
	_ = wErr.Close()

	mu.Lock()
	n := submits
	mu.Unlock()
	if n != 1 {
		t.Fatalf("submits=%d, want 1", n)
	}
	if !strings.Contains(got, "fab: job "+jobID+" submitted") {
		t.Fatalf("stderr does not carry the submitted line: %q", got)
	}
}
