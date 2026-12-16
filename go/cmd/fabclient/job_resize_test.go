package main

import (
	"net"
	"os"
	"path/filepath"
	"regexp"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

// The front hands gen5's fabclient every `fab job VERB JOB` whose root gen3's job-root probes miss (kept-client patch
// 210, readJob), writes included: a job in another seat's project is the usual one. gen3's cmd/fabc serves resize and
// reconcile; this client parsed flags before it judged the verb, so `fab job resize JOB --cores N` for another seat's
// job answered 'fab: unknown flag "--cores"' and never asked fabd, whose job.cancel authority decides a resize.
func TestJobResizeReachesFabd(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		job := fabclient.Str(req["job"])
		switch {
		case job == "job_other":
			return map[string]any{"ok": false, "error": "FORBIDDEN", "detail": "DENIED"}, true
		case req["op"] == "job.resize":
			return map[string]any{"ok": true, "said": "resized " + job + " to " + fabclient.PyStr(req["cores"]) + " cores"}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fabclient.Str(req["op"])}, true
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
	if r := last(); r["op"] != "job.resize" || r["job"] != "job_a" || r["project"] != "project-p" || fabclient.NumInt(r["cores"]) != 24 {
		t.Fatalf("resize req = %#v", r)
	}

	// --cores=N spelling, and --wall-min sent as whole milliseconds; a fabd that drops the wall is said, never "raised".
	code, _, errOut = captureRun([]string{"job", "resize", "job_a", "--cores=2", "--wall-min", "0.5", "--client-root", rootDir})
	if code == 0 || !strings.Contains(errOut, "raised no wall") {
		t.Fatalf("resize wall: code=%d err=%q", code, errOut)
	}
	if r := last(); fabclient.NumInt(r["cores"]) != 2 || fabclient.NumInt(r["wall_ms"]) != 30000 {
		t.Fatalf("resize wall req = %#v", r)
	}

	// Another seat's job: fabd's own refusal reaches the caller, with or without --reason.
	for _, extra := range [][]string{nil, {"--reason", "why"}} {
		argv := append([]string{"job", "resize", "job_other", "--project", "project-p", "--cores", "24", "--client-root", rootDir}, extra...)
		code, _, errOut = captureRun(argv)
		if code != fabclient.ExitRefused || !strings.Contains(errOut, "REFUSED FORBIDDEN") || strings.Contains(errOut, "unknown flag") {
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
		if code != fabclient.ExitRefused || out != "" || !strings.Contains(errOut, "REFUSED UNSERVED") ||
			!strings.Contains(errOut, "job reconcile") || !strings.Contains(errOut, "queue-wide") {
			t.Errorf("%v: code=%d out=%q err=%q", argv, code, out, errOut)
		}
	}
}

// Every Gen3 verb must be served or explicitly redirect users to a supported client and daemon.
func TestJobVerbsCoverGen3s(t *testing.T) {
	src, err := os.ReadFile(filepath.Join("..", "..", "client", "cmd", "fabc", "main.go"))
	if err != nil {
		t.Fatal(err)
	}
	m := regexp.MustCompile(`usage: fab job ([a-z]+(?:\|[a-z]+)+) JOB`).FindSubmatch(src)
	if m == nil {
		t.Fatal("gen3 cmd/fabc/main.go names no `usage: fab job VERB|VERB JOB` line")
	}
	verbs := strings.Split(string(m[1]), "|")
	if len(verbs) < 5 {
		t.Fatalf("gen3's job verbs read as %v", verbs)
	}
	for _, verb := range verbs {
		code, out, errOut := captureRun([]string{"job", verb, "--help"})
		if verb == "reconcile" && (!strings.Contains(out, "unavailable") || !strings.Contains(out, "queue-wide")) {
			t.Errorf("reconcile help must explain the refusal and alternative: %q", out)
		}
		if code != 0 || !strings.Contains(out, "usage:") {
			t.Fatalf("fab job %s (gen3 serves it): exit=%d out=%q err=%q", verb, code, out, errOut)
		}
	}
}
