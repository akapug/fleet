package fabclient

import (
	"net"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestJobResizeReachesFabd(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		job := fabd.Str(req["job"])
		switch {
		case job == "job_other":
			return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "DENIED"}, true
		case req["op"] == "job.resize":
			return map[string]any{"ok": true, "said": "resized " + job + " to " + fabd.PyStr(req["cores"]) + " cores"}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fabd.Str(req["op"])}, true
	})
	last := func() map[string]any {
		mu.Lock()
		defer mu.Unlock()
		if len(reqs) == 0 {
			return nil
		}
		return reqs[len(reqs)-1]
	}

	// The reported argv shape: --project before --cores.
	code, out, errOut := captureRun([]string{"job", "resize", "job_a", "--project", "project-p", "--cores", "24", "--client-root", rootDir})
	if code != 0 || strings.TrimSpace(out) != "resized job_a to 24 cores" || strings.Contains(errOut, "unknown flag") {
		t.Fatalf("resize: code=%d out=%q err=%q", code, out, errOut)
	}
	if r := last(); r["op"] != "job.resize" || r["job"] != "job_a" || r["project"] != "project-p" || fabd.NumInt(r["cores"]) != 24 {
		t.Fatalf("resize req = %#v", r)
	}

	// --cores=N spelling, and --wall-min sent as whole milliseconds; a fabd that drops the wall is said, never "raised".
	code, _, errOut = captureRun([]string{"job", "resize", "job_a", "--cores=2", "--wall-min", "0.5", "--client-root", rootDir})
	if code == 0 || !strings.Contains(errOut, "raised no wall") {
		t.Fatalf("resize wall: code=%d err=%q", code, errOut)
	}
	if r := last(); fabd.NumInt(r["cores"]) != 2 || fabd.NumInt(r["wall_ms"]) != 30000 {
		t.Fatalf("resize wall req = %#v", r)
	}

	// Another seat's job: fabd's own refusal reaches the caller, with or without --reason.
	for _, extra := range [][]string{nil, {"--reason", "why"}} {
		argv := append([]string{"job", "resize", "job_other", "--project", "project-p", "--cores", "24", "--client-root", rootDir}, extra...)
		code, _, errOut = captureRun(argv)
		if code != fabd.ExitRefused || !strings.Contains(errOut, "REFUSED FORBIDDEN: job_other is not in project project-p") || strings.Contains(errOut, "unknown flag") {
			t.Fatalf("resize another seat's job %v: code=%d err=%q", extra, code, errOut)
		}
		if r := last(); r["op"] != "job.resize" || r["job"] != "job_other" {
			t.Fatalf("resize another seat's job %v never asked fabd: last req %#v", extra, r)
		}
	}

	// Usage refusals name the real cause and send nothing.
	before := len(reqs)
	for _, tc := range []struct {
		argv []string
		want string
	}{
		{[]string{"job", "resize", "job_a"}, "usage: fab job resize"},
		{[]string{"job", "resize", "job_a", "--cores", "0"}, "usage: fab job resize"},
		{[]string{"job", "resize", "job_a", "--wall-min", "-1"}, "--wall-min"},
		{[]string{"job", "resize", "--cores", "2"}, "name a job"},
		{[]string{"job", "frobnicate", "job_a", "--cores", "2"}, "unknown verb \"frobnicate\""},
		{[]string{"job", "get", "job_a", "--cores", "2"}, "are fab job resize's"},
		{[]string{"job", "get", "job_a", "--decision", "failed"}, "is fab job reconcile's"},
	} {
		code, _, errOut = captureRun(append(tc.argv, "--client-root", rootDir))
		if code == 0 || !strings.Contains(errOut, tc.want) || strings.Contains(errOut, "unknown flag") {
			t.Fatalf("%v: code=%d err=%q, want %q", tc.argv, code, errOut, tc.want)
		}
	}
	if len(reqs) != before {
		t.Fatalf("a usage refusal sent %d request(s)", len(reqs)-before)
	}
}

// A waiting job says why it waits, on one line; its sender's new class for it goes to fabd as named, and a call that could
// be read two ways sends nothing.
func TestJobWaitingAndPriority(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		if req["op"] == "job.priority" {
			return map[string]any{"ok": true, "said": "job_a waits as p0 now (it was normal)"}, true
		}
		return map[string]any{"ok": true, "queued": []any{map[string]any{"job_id": "job_a", "priority": "normal", "cpu_millicores": 4000,
			"waited_s": 61, "submitted_by": "prn_bacbcf9eae8e0cf7fa5a1c46", "reason": "no node has\n4 cores free",
			"queue": map[string]any{"waiting_on": "pinned to n1"}, "serves": map[string]any{"seat": "fleet", "lane": "lane/x"}}}}, true
	})
	code, out, errOut := captureRun([]string{"job", "list", "--waiting", "--client-root", rootDir})
	if want := "job_a normal 4 cores waited 61s fleet/lane/x: waiting on the caller: pinned to n1; no node has 4 cores free\n"; code != 0 || out != want {
		t.Fatalf("waiting: code=%d out=%q err=%q, want %q", code, out, errOut, want)
	}
	code, out, errOut = captureRun([]string{"job", "priority", "job_a", "p0", "--client-root", rootDir})
	if last := reqs[len(reqs)-1]; code != 0 || !strings.Contains(out, "waits as p0") || last["job"] != "job_a" || last["priority"] != "p0" {
		t.Fatalf("priority: code=%d out=%q err=%q sent %v", code, out, errOut, last)
	}
	sent := len(reqs)
	for _, argv := range [][]string{{"job", "priority", "job_a"}, {"job", "list", "--waiting", "--running"}, {"job", "get", "job_a", "--waiting"}} {
		if code, _, _ := captureRun(append(argv, "--client-root", rootDir)); code == 0 || len(reqs) != sent {
			t.Fatalf("%v: code=%d, %d request(s) sent", argv, code, len(reqs)-sent)
		}
	}
}

// A successful queue pass is not a decision on job_a. Checking the reply is too late.
func TestJobReconcileRefusedBeforeQueueSweep(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		t.Errorf("unexpected request: %v", req["op"])
		return map[string]any{"ok": true}, true
	})
	for _, argv := range [][]string{
		{"job", "reconcile", "job_a", "--decision", "failed"},
		{"job", "reconcile", "job_a", "not-started"},
		{"job", "reconcile", "job_a"},
	} {
		code, out, errOut := captureRouted(append(argv, "--client-root", rootDir))
		if code != fabd.ExitRefused || out != "" || !strings.Contains(errOut, "REFUSED UNSERVED") ||
			!strings.Contains(errOut, "job reconcile") || !strings.Contains(errOut, "queue-wide") {
			t.Errorf("%v: code=%d out=%q err=%q", argv, code, out, errOut)
		}
	}
}

// Every client job verb must be served or explicitly redirect users to a supported client and daemon.
func TestJobVerbsCoverFabcUsage(t *testing.T) {
	src, err := os.ReadFile(filepath.Join("..", "fabc", "main.go"))
	if err != nil {
		t.Fatal(err)
	}
	m := regexp.MustCompile(`usage: fab job ([a-z]+(?:\|[a-z]+)+) JOB`).FindSubmatch(src)
	if m == nil {
		t.Fatal("client cmd/fabc/main.go names no `usage: fab job VERB|VERB JOB` line")
	}
	verbs := strings.Split(string(m[1]), "|")
	if len(verbs) < 5 {
		t.Fatalf("client job verbs read as %v", verbs)
	}
	for _, verb := range verbs {
		code, out, errOut := captureRun([]string{"job", verb, "--help"})
		if verb == "reconcile" && (!strings.Contains(out, "unavailable") || !strings.Contains(out, "queue-wide")) {
			t.Errorf("reconcile help must explain the refusal and alternative: %q", out)
		}
		if code != 0 || !strings.Contains(out, "usage:") {
			t.Fatalf("fab job %s (client serves it): exit=%d out=%q err=%q", verb, code, out, errOut)
		}
	}
}

// A release has another client beside this one. It took --timeout, this one refused it, and which of the two a
// call runs depends on whether the job's project is known here. The release follower waits in looks of --timeout
// 60: it got a usage text for an answer, and gave a build up that ran on.
func TestJobWaitEndsOnItsTimeoutWhileTheJobRuns(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		job := map[string]any{"job_id": req["job"], "revision": 1, "state": "RUNNING", "node": "n", "terminal": false}
		if req["job"] == "job_done" {
			job["state"], job["terminal"], job["exit_code"] = "SUCCEEDED", true, 0
		} else {
			if req["job"] == "job_queued" {
				job["state"], job["node"] = "ACCEPTED", nil
			}
			if req["seen_revision"] != nil {
				time.Sleep(time.Duration(fabd.NumInt(req["timeout_ms"])) * time.Millisecond)
			}
		}
		return map[string]any{"ok": true, "job": job}, true
	})
	wait := func(more ...string) (int, string, string) {
		return captureRun(append([]string{"job", "wait", "--project", "project-p", "--client-root", rootDir}, more...))
	}
	began := time.Now()
	code, out, errOut := wait("job_a", "--timeout", "1")
	if code != 124 || out != "" || !strings.Contains(errOut, "job_a: the wait ended on its --timeout 1; last observed state: RUNNING") || time.Since(began) > 20*time.Second {
		t.Fatalf("a running job: code=%d out=%q err=%q after %s", code, out, errOut, time.Since(began))
	}
	if code, out, errOut = wait("job_queued", "--timeout", "1"); code != 124 || out != "" || !strings.Contains(errOut, "job_queued: the wait ended on its --timeout 1; last observed state: ACCEPTED") || strings.Contains(errOut, "still runs") {
		t.Fatalf("a job awaiting placement: code=%d out=%q err=%q", code, out, errOut)
	}
	if code, out, errOut = wait("job_done", "--timeout", "60"); code != 0 || !strings.Contains(out, "SUCCEEDED") {
		t.Fatalf("a job that ended: code=%d out=%q err=%q", code, out, errOut)
	}
}
