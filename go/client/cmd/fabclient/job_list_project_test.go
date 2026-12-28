package main

import (
	"encoding/json"
	"net"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

// danger: reached-people: the job list names the project it lists in its first line, so a reader off one checkout is not
// told another project's jobs. The line goes on stderr in BOTH forms: --json stdout stays the clean doc (the output of
// --json must not change), and the plain form's stdout stays the JSON array. --project wins and is what is said.
func TestJobListNamesTheProjectItLists(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	var mu sync.Mutex
	var reqs []map[string]any
	startFakeServer(t, rootDir, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		reqs = append(reqs, req)
		mu.Unlock()
		switch req["op"] {
		case "job.list":
			return map[string]any{"ok": true, "jobs": []any{
				map[string]any{"job_id": "job_a", "state": "SUCCEEDED", "terminal": true, "exit_code": 0},
			}}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})

	// Plain form: the project is named on stderr, stdout stays the JSON array.
	code, out, errOut := captureRun([]string{"job", "list", "--client-root", rootDir})
	if code != 0 {
		t.Fatalf("job list: code=%d err=%q", code, errOut)
	}
	if !strings.Contains(errOut, "project project-p") {
		t.Fatalf("plain job list does not name the project: %q", errOut)
	}
	if !strings.HasPrefix(strings.TrimSpace(out), "[") {
		t.Fatalf("plain job list stdout is not the JSON array: %q", out)
	}

	// --json form: the project is still named on stderr, and stdout stays the clean doc.
	code, out, errOut = captureRun([]string{"job", "list", "--json", "--client-root", rootDir})
	if code != 0 {
		t.Fatalf("job list --json: code=%d err=%q", code, errOut)
	}
	if !strings.Contains(errOut, "project project-p") {
		t.Fatalf("--json job list does not name the project: %q", errOut)
	}
	var doc map[string]any
	if err := json.Unmarshal([]byte(out), &doc); err != nil {
		t.Fatalf("--json job list stdout is not clean JSON: %v (%q)", err, out)
	}
	if _, has := doc["jobs"]; !has {
		t.Fatalf("--json job list doc has no jobs: %q", out)
	}

	// --project wins: the named project is what is said.
	code, _, errOut = captureRun([]string{"job", "list", "--project", "chosen", "--client-root", rootDir})
	if code != 0 {
		t.Fatalf("job list --project: code=%d err=%q", code, errOut)
	}
	if !strings.Contains(errOut, "project chosen") {
		t.Fatalf("--project does not win in the first line: %q", errOut)
	}
}
