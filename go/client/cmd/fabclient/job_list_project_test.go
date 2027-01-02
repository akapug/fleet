package fabclient

import (
	"encoding/json"
	"maps"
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

	code1, out1, err1 := captureRun([]string{"job", "list", "--limit", "2", "--client-root", rootDir})
	code2, out2, err2 := captureRun([]string{"job", "list", "--limit", "2", "--before", "41", "--client-root", rootDir})
	if code1 != 0 || code2 != 0 {
		t.Fatalf("paged job list: code1=%d err1=%q code2=%d err2=%q", code1, err1, code2, err2)
	}
	if out1 != out2 {
		t.Fatalf("page 1 and --before page differ:\npage1:\n%s\npage2:\n%s", out1, out2)
	}
	if strings.Count(strings.TrimSpace(out1), "\n") < 2 {
		t.Fatalf("plain job list printed as one long line instead of over many lines: %q", out1)
	}
	if code, _, errOut := captureRun([]string{"job", "list", "job_x", "--client-root", rootDir}); code == 0 || !strings.Contains(errOut, "job_x") {
		t.Fatalf("job list job_x should be refused: code=%d err=%q", code, errOut)
	}
	for _, bad := range [][]string{{"job", "list", "--live"}, {"job", "list", "--runing"}, {"job", "list", "--nope"}, {"job", "list", "--before", "-1"}} {
		if code, _, _ := captureRun(append(bad, "--client-root", rootDir)); code == 0 {
			t.Fatalf("%v should be refused", bad)
		}
	}

	// Cut lines (next_before and held_since) and --running / --before wire fields live on the one job list client.
	cutRoot := filepath.Join(t.TempDir(), "cut-root")
	var cutMu sync.Mutex
	var cutReply map[string]any
	var cutReqs []map[string]any
	startFakeServer(t, cutRoot, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		cutMu.Lock()
		cutReqs = append(cutReqs, req)
		rep := map[string]any{
			"ok": true,
			"jobs": []any{
				map[string]any{
					"job_id":    "job_a",
					"state":     "ACCEPTED",
					"reason":    "a is held; b is interactive",
					"resources": map[string]any{"cpu_millicores": 24000, "memory_bytes": 123456},
					"placement": map[string]any{"host": "fixture"},
					"queue":     map[string]any{"waited_s": 100, "next_attempt_at": 230, "placement_eta_s": nil},
				},
				map[string]any{"job_id": "job_b", "state": "SUCCEEDED", "terminal": true, "exit_code": 0},
			},
		}
		maps.Copy(rep, cutReply)
		cutMu.Unlock()
		return rep, true
	})
	for _, c := range []struct {
		what  string
		reply map[string]any
		argv  []string
		want  string
	}{
		{"a page short of the limit", map[string]any{"next_before": 41}, []string{"--limit", "2500"}, "cut at 2 jobs, the most one answer holds (read.page_rows); older ones: --before 41"},
		{"a page with no limit asked", map[string]any{"next_before": 41}, nil, "--before 41"},
		{"the end of fabd's record", map[string]any{"next_before": nil, "held_since": 1797882980.5, "held_where": "fabd.sqlite3"}, []string{"--limit", "2500"}, "the record of finished jobs begins at 2026-12-21T19:56:21Z; older ones: --since 24h (or 7d, 14d); one reads by its id (fab job get JOB)"},
		{"all that was asked, and more exist", map[string]any{"next_before": 41}, []string{"--limit", "2"}, "cut at 2 jobs, the --limit asked; older ones: --before 41"},
		{"every job there is", map[string]any{"next_before": nil}, []string{"--limit", "2500"}, ""},
	} {
		cutMu.Lock()
		cutReply = c.reply
		cutMu.Unlock()
		code, out, errout := captureRun(append(append([]string{"job", "list"}, c.argv...), "--client-root", cutRoot))
		if code != 0 || !strings.Contains(out, "job_b") || strings.Contains(out, "cut") {
			t.Fatalf("%s: code=%d out=%q", c.what, code, out)
		}
		for _, wantMeta := range []string{"a is held; b is interactive", "placement_eta_s", "null", "next_attempt_at", "cpu_millicores", "24000"} {
			if !strings.Contains(out, wantMeta) {
				t.Fatalf("%s: lost %q in %s", c.what, wantMeta, out)
			}
		}
		if !strings.Contains(errout, "project ") {
			t.Fatalf("%s: stderr lacks project line: %q", c.what, errout)
		}
		if c.want != "" && !strings.Contains(errout, c.want) {
			t.Fatalf("%s: stderr %q, want %q", c.what, errout, c.want)
		}
		if c.want == "" && strings.Contains(errout, "cut") {
			t.Fatalf("%s: stderr carries unexpected cut line: %q", c.what, errout)
		}
	}
	cutMu.Lock()
	cutReply = nil
	cutMu.Unlock()
	if code, _, errOut := captureRun([]string{"job", "list", "--running", "--before", "41", "--client-root", cutRoot}); code != 0 {
		t.Fatalf("--running --before 41: code=%d err=%q", code, errOut)
	}
	cutMu.Lock()
	last := cutReqs[len(cutReqs)-1]
	cutMu.Unlock()
	if last["live"] != true || last["before"] != float64(41) {
		t.Fatalf("--running --before 41 sent %v", last)
	}
}

func TestJobListUnknownFlagNamesItsOptionsAndProject(t *testing.T) {
	rootDir := filepath.Join(t.TempDir(), "client-root")
	code, _, errOut := captureRun([]string{"job", "list", "--repo", "/some/folder", "--client-root", rootDir})
	if code != 1 {
		t.Fatalf("job list --repo: code=%d, want 1", code)
	}
	for _, want := range []string{
		`unknown flag "--repo"`,
		"--project P", "--running", "--waiting", "--failed",
		"--since T", "--before T", "--limit N", "--json",
		"lists the jobs of a project, not of one folder",
	} {
		if !strings.Contains(errOut, want) {
			t.Fatalf("job list --repo stderr %q, want it to contain %q", errOut, want)
		}
	}
	// The other verbs still read the old form: their unknown-flag line is the jobUsage, not list's options.
	code, _, errOut = captureRun([]string{"job", "get", "job_x", "--nope", "--client-root", rootDir})
	if code != 1 || !strings.Contains(errOut, "fab job get: unknown flag") {
		t.Fatalf("job get --nope: code=%d err=%q, want the old form", code, errOut)
	}
}
