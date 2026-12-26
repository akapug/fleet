package main

import (
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"sync"
	"testing"
)

func submittedBooking(t *testing.T, args []string, envBooking string) (string, bool) {
	t.Helper()
	t.Setenv("FAB_HOME", t.TempDir())
	repo, tree := initGitBranchRepo(t, "main")
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var booking any
	var saw bool
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "pack_threads": 1, "tree": tree}, true
		case "input.have":
			return map[string]any{"ok": true, "manifest": true, "missing": []any{}, "chunk_bytes": 16 << 20,
				"blob_ranges": true, "received": map[string]any{}, "busy": []any{}, "writer_timeout_s": 120}, true
		case "job.submit":
			mu.Lock()
			booking, saw = req["booking"], true
			mu.Unlock()
			rcpt, _ := json.Marshal(map[string]any{"outcome": "ACCEPTED", "receipt_id": "rcpt_1", "commit_seq": 1})
			return map[string]any{
				"ok":         true,
				"job":        "job_14968",
				"project_id": "demo",
				"state":      "ACCEPTED",
				"receipt":    string(rcpt),
				"replayed":   false,
			}, true
		case "job.wait":
			return map[string]any{
				"ok": true,
				"job": map[string]any{
					"job_id": "job_14968", "state": "SUCCEEDED", "node": "n001",
					"terminal": true, "exit_code": 0, "revision": 2,
				},
			}, true
		case "job.log":
			return map[string]any{"ok": true, "text": "", "next": 0, "eof": true, "total": 0, "stored": 0}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})
	t.Setenv("FAB_BOOKING", envBooking)
	t.Setenv("FABD_CLIENT_ROOT", "")
	// Run from a folder with no .git, the way the rounds run the source: the tooth then says so wherever it runs, not
	// only on a box that copies the source without its .git. Same idiom as route_test.go and status_job_node_verbs_test.go.
	origWD, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chdir(origWD) })
	if err := os.Chdir(t.TempDir()); err != nil {
		t.Fatal(err)
	}
	// --repo names the repository this test made: the client reads HEAD and its tree from repoDir, which is "." when
	// no --repo is named (main.go), so without it the test read whatever checkout it happened to run in and died with
	// "fab: git rev-parse failed: fatal: not a git repository" where the source stands without a .git (the rounds run
	// it so). The kept client's own test names its repo the same way: 800-fabc_booking_attribution.patch's
	// current_booking_attribution_test.go passes "--repo", makeGitRepo(t). Every other caller of initGitBranchRepo in this
	// package passes the path it got; this one was the only to drop it.
	code, _, stderr := captureRun(append(args, "--client-root", rootDir, "--repo", repo,
		"--no-snapshot", "--detach", "--quiet", "--", "true"))
	if code != 0 {
		t.Fatalf("fab %v (FAB_BOOKING=%q) exit = %d, want 0; stderr=%q", args, envBooking, code, stderr)
	}
	mu.Lock()
	defer mu.Unlock()
	if !saw {
		t.Fatal("no job.submit observed")
	}
	got, _ := booking.(string)
	return got, booking != nil
}

// The criterion's exact line shape, --booking B --input FILE: the booking reaches job.submit's extra, as fabd reads it
// (engine.rs BOOKING_KEY). A flag one client knows for a verb and the other does not is red here first.
func TestBookingFlagReachesJobSubmit(t *testing.T) {
	inFile := filepath.Join(t.TempDir(), "data.txt")
	if err := os.WriteFile(inFile, []byte("hi\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"test", "--booking", "b1700-abc123", "--input", inFile},
		{"test", "--booking", "b1700-abc123"},
	} {
		got, ok := submittedBooking(t, args, "")
		if !ok || got != "b1700-abc123" {
			t.Fatalf("fab %v: job.submit booking=(%q, ok=%v), want (%q, true)", args, got, ok, "b1700-abc123")
		}
	}
	// The env fallback and the override, the two arms the kept client's test holds too.
	if got, _ := submittedBooking(t, []string{"test"}, "b1700-env456"); got != "b1700-env456" {
		t.Fatalf("FAB_BOOKING=b1700-env456: booking=%q, want b1700-env456", got)
	}
	if got, _ := submittedBooking(t, []string{"test", "--booking", "b1700-flag78"}, "b1700-env456"); got != "b1700-flag78" {
		t.Fatalf("--booking over FAB_BOOKING: booking=%q, want b1700-flag78", got)
	}
	// Absent both, no booking field is sent: the kept client's current_booking_attribution_test.go holds the same.
	if got, ok := submittedBooking(t, []string{"test"}, ""); ok {
		t.Fatalf("no --booking and no FAB_BOOKING: sent booking=%q, want none", got)
	}
}

func TestBookingWithInputAndHubPortReachesPreviewAndSubmit(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FAB_BOOKING", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	repo, tree := initGitBranchRepo(t, "main")
	rootDir := filepath.Join(t.TempDir(), "client-root")
	inFile := filepath.Join(t.TempDir(), "payload.txt")
	if err := os.WriteFile(inFile, []byte("load-test\n"), 0o600); err != nil {
		t.Fatal(err)
	}

	rig := newHubPortRig(t, 1)
	port := rig.ports[0]
	var mu sync.Mutex
	var previewReq, submitReq map[string]any
	rcpt, _ := json.Marshal(map[string]any{"outcome": "ACCEPTED", "receipt_id": "rcpt_hub_book", "commit_seq": 1})
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		defer mu.Unlock()
		switch fmt.Sprint(req["op"]) {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "pack_threads": 1, "tree": tree}, true
		case "input.have":
			return map[string]any{"ok": true, "manifest": true, "missing": []any{}, "chunk_bytes": 16 << 20,
				"blob_ranges": true, "received": map[string]any{}, "busy": []any{}, "writer_timeout_s": 120}, true
		case "job.preview", "hub.port.preview":
			previewReq = req
			return map[string]any{"ok": true, "host": "node-a", "transport_host": "node-a", "hub_port_place_wait_s": 1800}, true
		case "job.submit":
			submitReq = req
			return map[string]any{"ok": true, "job": "job_book_hub", "project_id": "demo", "state": "ACCEPTED",
				"receipt": string(rcpt), "replayed": false}, true
		case "job.wait":
			return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_book_hub", "state": "SUCCEEDED",
				"node": "node-a", "terminal": true, "exit_code": 0, "revision": 2}}, true
		case "job.log":
			return map[string]any{"ok": true, "text": "", "next": 0, "eof": true, "total": 0, "stored": 0}, true
		default:
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": fmt.Sprint(req["op"])}, true
		}
	})

	origWD, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chdir(origWD) })
	if err := os.Chdir(t.TempDir()); err != nil {
		t.Fatal(err)
	}

	args := []string{
		"test", "--booking", "b1700-load99", "--input", inFile,
		"--hub-port", fmt.Sprint(port),
		"--client-root", rootDir, "--repo", repo, "--no-snapshot", "--quiet", "--", "true",
	}
	code, _, stderr := captureRun(args)
	if code != 0 {
		t.Fatalf("fab %v exit = %d, want 0; stderr=%q", args, code, stderr)
	}
	mu.Lock()
	defer mu.Unlock()
	if previewReq == nil || submitReq == nil {
		t.Fatalf("missing RPCs: preview=%v submit=%v", previewReq != nil, submitReq != nil)
	}
	for name, req := range map[string]map[string]any{"job.preview": previewReq, "job.submit": submitReq} {
		if req["booking"] != "b1700-load99" {
			t.Errorf("%s booking = %#v, want b1700-load99", name, req["booking"])
		}
		if fmt.Sprint(req["input"]) == "" {
			t.Errorf("%s missing input digest", name)
		}
		ports, _ := req["hub_ports"].([]any)
		if len(ports) != 1 || fmt.Sprint(ports[0]) != fmt.Sprint(port) {
			t.Errorf("%s hub_ports = %#v, want [%d]", name, req["hub_ports"], port)
		}
	}
}
