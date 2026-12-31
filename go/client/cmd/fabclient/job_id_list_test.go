package fabclient

import (
	"encoding/base64"
	"encoding/json"
	"net"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"
)

func TestJobListGetShowWaitCarryIDAndFailedListGivesLogCmd(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	f1 := map[string]any{"job_id": "job_fail000000000000000001", "state": "FAILED", "terminal": true, "exit_code": 1,
		"submitted_by": "laptop/laptop-box", "serves": map[string]any{"seat": "seat-a", "lane": "lane/demo"}}
	f2 := map[string]any{"job_id": "job_fail000000000000000002", "state": "FAILED", "terminal": true, "exit_code": 2,
		"submitted_by": "prn_secret_login"}
	ok := map[string]any{"job_id": "job_ok00000000000000000003", "state": "SUCCEEDED", "terminal": true, "exit_code": 0}
	startFakeServer(t, rootDir, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		switch req["op"] {
		case "job.list":
			if req["state"] == "FAILED" {
				return map[string]any{"ok": true, "jobs": []any{f1, f2}, "filters": map[string]any{"state": "FAILED"}}, true
			}
			return map[string]any{"ok": true, "jobs": []any{f1, ok}}, true
		case "job.get", "job.wait":
			return map[string]any{"ok": true, "job": map[string]any{"job_id": req["job"], "node": "n1", "state": "SUCCEEDED", "terminal": true, "exit_code": 0, "revision": 2}}, true
		case "job.log":
			return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte("red failure line\n")), "next": 17, "eof": true}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})

	// 1. job list --json carries id == job_id.
	code, out, errOut := captureRun([]string{"job", "list", "--json", "--client-root", rootDir})
	if code != 0 {
		t.Fatalf("job list --json: code=%d err=%q", code, errOut)
	}
	var listDoc struct {
		Jobs []map[string]any `json:"jobs"`
	}
	if err := json.Unmarshal([]byte(out), &listDoc); err != nil || len(listDoc.Jobs) != 2 {
		t.Fatalf("job list --json: err=%v jobs=%v", err, listDoc.Jobs)
	}
	for _, r := range listDoc.Jobs {
		if r["id"] == nil || r["id"] != r["job_id"] {
			t.Fatalf("row missing matching id: %v", r)
		}
	}

	// 2. job get, show, wait carry id == job_id.
	for _, verb := range []string{"get", "show", "status", "wait"} {
		code, out, errOut := captureRun([]string{"job", verb, "job_ok00000000000000000003", "--client-root", rootDir})
		var doc map[string]any
		if code != 0 || json.Unmarshal([]byte(out), &doc) != nil || doc["id"] != "job_ok00000000000000000003" || doc["job_id"] != "job_ok00000000000000000003" {
			t.Fatalf("job %s: code=%d err=%q doc=%v", verb, code, errOut, doc)
		}
	}

	// 3. job list --failed --json gives id, job_id, lane, seat, log_cmd; cross-project keeps --project; list -> log works in 2 calls.
	code, out, errOut = captureRun([]string{"job", "list", "--failed", "--json", "--client-root", rootDir})
	var failedDoc struct {
		Jobs []map[string]any `json:"jobs"`
	}
	if code != 0 || json.Unmarshal([]byte(out), &failedDoc) != nil || len(failedDoc.Jobs) != 2 {
		t.Fatalf("failed list: code=%d err=%q out=%q", code, errOut, out)
	}
	r0, r1 := failedDoc.Jobs[0], failedDoc.Jobs[1]
	if r0["id"] != "job_fail000000000000000001" || r0["job_id"] != r0["id"] || r0["lane"] != "lane/demo" || r0["seat"] != "seat-a" || r0["log_cmd"] != "fab job log job_fail000000000000000001" {
		t.Fatalf("failed row 0 = %v", r0)
	}
	if r1["seat"] != "" || r1["lane"] != "" || r1["log_cmd"] != "fab job log job_fail000000000000000002" {
		t.Fatalf("unnamed failed row leaked submitted_by: %v", r1)
	}
	code, out, _ = captureRun([]string{"job", "list", "--failed", "--json", "--project", "other-proj", "--client-root", rootDir})
	var pDoc struct {
		Jobs []map[string]any `json:"jobs"`
	}
	if code != 0 || json.Unmarshal([]byte(out), &pDoc) != nil || pDoc.Jobs[0]["log_cmd"] != "fab job log job_fail000000000000000001 --project other-proj" {
		t.Fatalf("cross-project log_cmd: code=%d out=%q", code, out)
	}
	code, out, errOut = captureRun([]string{"job", "log", r0["id"].(string), "--client-root", rootDir})
	if code != 0 || !strings.Contains(out, "red failure line") {
		t.Fatalf("job log via id: code=%d out=%q err=%q", code, out, errOut)
	}

	// 4. Conflicting or misplaced --failed flags refuse before sending an RPC.
	mu.Lock()
	nBefore := len(reqs)
	mu.Unlock()
	for _, argv := range [][]string{{"job", "list", "--failed", "--running"}, {"job", "list", "--failed", "--waiting"}, {"job", "get", "job_ok00000000000000000003", "--failed"}} {
		if code, _, _ := captureRun(append(argv, "--client-root", rootDir)); code == 0 {
			t.Fatalf("%v exited 0", argv)
		}
	}
	mu.Lock()
	defer mu.Unlock()
	if len(reqs) != nBefore {
		t.Fatalf("refused --failed forms sent %d RPC(s)", len(reqs)-nBefore)
	}
}

func TestJobListLinesGivesOneLineAJobs(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	long := strings.Repeat("x", 90)
	nowMs := time.Now().UnixMilli()
	jobs := []any{
		map[string]any{"job_id": "job_line00000000000000000001", "state": "RUNNING", "node": "node-a",
			"serves":     map[string]any{"seat": "seat-a", "lane": "lane/demo"},
			"created_at": float64(nowMs-3600_000) / 1000.0, "command": []any{"fab", "test", long}},
		map[string]any{"job_id": "job_line00000000000000000002", "state": "ACCEPTED",
			"serves":     map[string]any{"seat": "seat-b"},
			"created_at": float64(nowMs-120_000) / 1000.0, "command": []any{"cargo", "test"}},
		map[string]any{"job_id": "job_line00000000000000000003", "state": "SUCCEEDED", "terminal": true, "exit_code": 0,
			"created_at": float64(nowMs-600_000) / 1000.0},
	}
	startFakeServer(t, rootDir, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		if req["op"] == "job.list" {
			return map[string]any{"ok": true, "jobs": jobs}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})

	// 1. --lines: three lines, each carrying its job's id; the node-less job says "-" and a nodeless seat too.
	code, out, errOut := captureRun([]string{"job", "list", "--lines", "--client-root", rootDir})
	if code != 0 {
		t.Fatalf("job list --lines: code=%d err=%q", code, errOut)
	}
	lines := strings.Split(strings.TrimRight(out, "\n"), "\n")
	if len(lines) != 3 {
		t.Fatalf("job list --lines gave %d lines, want 3: %q", len(lines), out)
	}
	for i, wantID := range []string{"job_line00000000000000000001", "job_line00000000000000000002", "job_line00000000000000000003"} {
		if !strings.HasPrefix(lines[i], wantID+"  ") {
			t.Fatalf("line %d = %q, want it to start with %q", i, lines[i], wantID)
		}
	}
	// The running row names its node, seat and state; the command cut at 80 letters ("fab test " is 9, so 71 x's
	// plus the ellipsis; nothing past that).
	if !strings.Contains(lines[0], "node-a") || !strings.Contains(lines[0], "seat-a") || !strings.Contains(lines[0], "RUNNING") {
		t.Fatalf("running line = %q", lines[0])
	}
	if !strings.Contains(lines[0], "fab test "+strings.Repeat("x", 71)+"…") || strings.Contains(lines[0], strings.Repeat("x", 72)) {
		t.Fatalf("command not cut at 80 letters: %q", lines[0])
	}
	// The nodeless job says "-" for node (it has a seat); the third (commandless) row says "-" for its command.
	if !strings.Contains(lines[1], "-  seat-b") {
		t.Fatalf("nodeless line lacks a dash for its node: %q", lines[1])
	}
	if !strings.HasSuffix(lines[2], "-") {
		t.Fatalf("commandless line does not end in -: %q", lines[2])
	}

	// 2. --lines --running asks the same of the live list.
	code, out, errOut = captureRun([]string{"job", "list", "--lines", "--running", "--client-root", rootDir})
	if code != 0 || len(strings.Split(strings.TrimRight(out, "\n"), "\n")) != 3 {
		t.Fatalf("job list --lines --running: code=%d out=%q err=%q", code, out, errOut)
	}
	mu.Lock()
	last := reqs[len(reqs)-1]
	mu.Unlock()
	if last["live"] != true {
		t.Fatalf("--lines --running sent %v", last)
	}

	// 3. The plain list still parses as JSON, byte for byte as before: --lines did not touch it.
	code, out, errOut = captureRun([]string{"job", "list", "--client-root", rootDir})
	if code != 0 {
		t.Fatalf("plain job list: code=%d err=%q", code, errOut)
	}
	var doc []map[string]any
	if err := json.Unmarshal([]byte(out), &doc); err != nil || len(doc) != 3 {
		t.Fatalf("plain job list no longer JSON: err=%v doc=%v out=%q", err, doc, out)
	}

	// 4. --lines with --waiting refuses before an RPC (as --compact does).
	mu.Lock()
	nBefore := len(reqs)
	mu.Unlock()
	if code, _, _ := captureRun([]string{"job", "list", "--lines", "--waiting", "--client-root", rootDir}); code == 0 {
		t.Fatalf("--lines --waiting exited 0")
	}
	mu.Lock()
	defer mu.Unlock()
	if len(reqs) != nBefore {
		t.Fatalf("refused --lines --waiting sent %d RPC(s)", len(reqs)-nBefore)
	}
}
