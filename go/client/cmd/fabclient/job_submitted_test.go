package fabclient

import (
	"io"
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
// reaches stderr before the wait could return: the submitted line is proved by arriving while the wait is still blocked.
// Then the job ends and run() is waited for: one left following wrote into the stderr of the tests after it.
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
			<-release // the job does not end until the test releases it
			return map[string]any{"ok": true, "job": map[string]any{"job_id": jobID, "state": "SUCCEEDED", "exit_code": 0,
				"revision": 2, "terminal": true}}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": "x"}, true
		}
	})

	// Run the client in a goroutine with stderr piped, so a blocked job.wait does not hang the test.
	origErr := os.Stderr
	rErr, wErr, _ := os.Pipe()
	os.Stderr = wErr
	done := make(chan struct{})
	go func() {
		defer close(done)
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
					_, _ = io.Copy(io.Discard, rErr)
					return
				}
			}
			if err != nil {
				found <- acc.String()
				_, _ = io.Copy(io.Discard, rErr)
				return
			}
		}
	}()

	var got string
	select {
	case got = <-found:
	case <-time.After(time.Minute): // a hang: the wait is blocked, so any line that arrives was flushed before it
		t.Fatalf("job id not in stderr; the submitted line was not flushed before the wait")
	}
	close(release)
	<-done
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
