package main

import (
	"encoding/base64"
	"encoding/json"
	"os"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabdtest"
)

// Capture the real command's two streams, without changing its reader or wire.
func captureLogCommand(t *testing.T, argv ...string) (int, string, string) {
	t.Helper()
	out, err := os.CreateTemp(t.TempDir(), "out")
	if err != nil {
		t.Fatal(err)
	}
	defer out.Close()
	errout, err := os.CreateTemp(t.TempDir(), "err")
	if err != nil {
		t.Fatal(err)
	}
	defer errout.Close()
	oldout, olderr := os.Stdout, os.Stderr
	os.Stdout, os.Stderr = out, errout
	defer func() { os.Stdout, os.Stderr = oldout, olderr }()
	code := run(argv)
	stdout, err := os.ReadFile(out.Name())
	if err != nil {
		t.Fatal(err)
	}
	stderr, err := os.ReadFile(errout.Name())
	if err != nil {
		t.Fatal(err)
	}
	return code, string(stdout), string(stderr)
}

func TestLogAliasesPageFinishedJob(t *testing.T) {
	for _, verb := range []string{"tail", "log", "logs"} {
		t.Run(verb, func(t *testing.T) {
			for _, exit := range []int{0, 7} {
				state := "SUCCEEDED"
				if exit != 0 {
					state = "FAILED"
				}
				s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
					if fields["project"] != "selected" || fields["job"] != "job-finished" {
						t.Errorf("scope changed: %s %+v", op, fields)
					}
					switch op {
					case "job.get":
						return map[string]any{"ok": true, "job": fabdtest.Job(state, map[string]any{"exit_code": exit})}
					case "job.log":
						if fields["offset"] == float64(0) {
							return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte("first\n")), "next": 6, "eof": false}
						}
						if fields["offset"] != float64(6) {
							t.Errorf("wrong next offset: %+v", fields)
						}
						return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte("last\n")), "next": 11, "eof": true}
					}
					t.Errorf("unexpected operation %s", op)
					return map[string]any{"ok": false, "error": "UNEXPECTED"}
				})
				code, out, errout := captureLogCommand(t, verb, "job-finished", "--project", "selected")
				if code != exit || out != "first\nlast\n" || errout != "" {
					t.Fatalf("exit=%d out=%q err=%q, want job exit %d", code, out, errout, exit)
				}
				seen := s.Seen()
				if len(seen) != 3 || seen[0].Op != "job.get" || seen[1].Op != "job.log" || seen[2].Op != "job.log" {
					t.Fatalf("not the canonical paged reader: %+v", seen)
				}
			}
		})
	}
}

func TestLogOfAJobFabdEndedEndsWithWhy(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.get" {
			return map[string]any{"ok": true, "job": fabdtest.Job("FAILED", map[string]any{"exit_code": -1, "reason": "SILENT: no output and no CPU for 300s"})}
		}
		return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte("banner\n")), "next": 7, "eof": true}
	})
	for _, argv := range [][]string{{"job", "log", "job-silent"}, {"log", "job-silent"}, {"log", "job-silent", "-n", "2"}} {
		_, out, _ := captureLogCommand(t, argv...)
		if !strings.HasPrefix(out, "banner\n") || !strings.HasSuffix(out, ": SILENT: no output and no CPU for 300s\n") {
			t.Fatalf("%v: the log's end does not say why: %q", argv, out)
		}
	}
}

func TestLogAliasesKeepLineSnapshot(t *testing.T) {
	for _, verb := range []string{"tail", "log", "logs"} {
		t.Run(verb, func(t *testing.T) {
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op == "job.get" {
					return map[string]any{"ok": true, "job": fabdtest.Job("FAILED", map[string]any{"exit_code": 7})}
				}
				if op != "job.log" || fields["lines"] != float64(2) {
					t.Errorf("not a two-line snapshot: %s %+v", op, fields)
				}
				return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte("two\nlines\n")), "eof": true}
			})
			code, out, errout := captureLogCommand(t, verb, "job-finished", "-n", "2")
			if code != 0 || out != "two\nlines\n" || !strings.Contains(errout, "finished, exit 7") || len(s.Seen()) != 2 {
				t.Fatalf("exit=%d out=%q err=%q seen=%+v", code, out, errout, s.Seen())
			}
		})
	}
}

func TestLogAliasesFollowTheExistingReader(t *testing.T) {
	for _, verb := range []string{"tail", "log", "logs"} {
		t.Run(verb, func(t *testing.T) {
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				switch op {
				case "job.get":
					return map[string]any{"ok": true, "job": fabdtest.Job("RUNNING", map[string]any{"terminal": false})}
				case "job.wait":
					return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", nil)}
				case "job.log":
					text, next := "start\n", 6
					if fields["offset"] == float64(6) {
						text, next = "end\n", 10
					}
					return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte(text)), "next": next, "eof": true}
				}
				t.Errorf("unexpected operation %s", op)
				return map[string]any{"ok": false, "error": "UNEXPECTED"}
			})
			code, out, errout := captureLogCommand(t, verb, "job-running")
			if code != 0 || out != "start\nend\n" || !strings.Contains(errout, "finished, exit 0") {
				t.Fatalf("exit=%d out=%q err=%q", code, out, errout)
			}
			seen := s.Seen()
			if len(seen) != 4 || seen[0].Op != "job.get" || seen[1].Op != "job.log" || seen[2].Op != "job.wait" || seen[3].Fields["offset"] != float64(6) {
				t.Fatalf("follow changed: %+v", seen)
			}
		})
	}
}

func TestLogAliasesPreserveSafeRefusal(t *testing.T) {
	for _, verb := range []string{"tail", "log", "logs"} {
		t.Run(verb, func(t *testing.T) {
			for _, job := range []string{"missing", "foreign-project-job"} {
				s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
					return map[string]any{"ok": false, "error": "DENIED"}
				})
				code, out, errout := captureLogCommand(t, verb, job)
				if code != 2 || out != "" || !strings.Contains(errout, "REFUSED DENIED") || strings.Contains(errout, job) {
					t.Fatalf("unsafe refusal: exit=%d out=%q err=%q", code, out, errout)
				}
				if seen := s.Seen(); len(seen) != 1 || seen[0].Op != "job.get" {
					t.Fatalf("read beyond refused scope: %+v", seen)
				}
			}
		})
	}
}

func TestLogAliasesHelpBeforeBinding(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		t.Errorf("help called %s", op)
		return map[string]any{"ok": false, "error": "UNEXPECTED"}
	})
	for _, verb := range []string{"tail", "log", "logs"} {
		code, out, errout := captureLogCommand(t, verb, "--help")
		if code != 0 || !strings.Contains(out, "fab log JOB") || !strings.Contains(out, "fab logs JOB") || errout != "" {
			t.Fatalf("help exit=%d out=%q err=%q", code, out, errout)
		}
		code, out, errout = captureLogCommand(t, verb)
		if code != 1 || out != "" || !strings.Contains(errout, "fab log JOB") {
			t.Fatalf("missing-job usage exit=%d out=%q err=%q", code, out, errout)
		}
	}
	if len(s.Seen()) != 0 {
		t.Fatalf("usage bound a job: %+v", s.Seen())
	}
}

// `fab status --limit` keeps the old bare spelling and refuses a bad count
// before the wire: bare reads the resident's configured rows, a count passes
// through, and --history with --limit is a usage refusal.
func TestStatusLimitSpellings(t *testing.T) {
	for _, tc := range []struct {
		argv  []string
		limit any // the value the wire must carry, nil for none
	}{
		{[]string{"status", "--limit"}, "default"},
		{[]string{"status", "local", "--limit"}, "default"},
		{[]string{"status", "--limit", "--json"}, "default"},
		{[]string{"status", "--limit", "0"}, float64(0)},
		{[]string{"status", "--limit", "7", "local"}, float64(7)},
		{[]string{"status"}, nil},
	} {
		t.Run(strings.Join(tc.argv, " "), func(t *testing.T) {
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				return map[string]any{"ok": true, "executors": []any{}, "queued": []any{}}
			})
			code, _, errout := captureLogCommand(t, tc.argv...)
			if code != 0 {
				t.Fatalf("exit=%d stderr=%q", code, errout)
			}
			seen := s.Seen()
			if len(seen) != 1 || seen[0].Op != "status.read" {
				t.Fatalf("seen = %+v", seen)
			}
			if seen[0].Fields["limit"] != tc.limit {
				t.Fatalf("limit = %v, want %v", seen[0].Fields["limit"], tc.limit)
			}
		})
	}
	for _, tc := range []struct {
		argv []string
		want string
	}{
		{[]string{"status", "--limit", "-1"}, "--limit needs a nonnegative whole number"},
		{[]string{"status", "--limit", "many"}, "--limit needs a nonnegative whole number"},
		{[]string{"status", "--limit", "5", "--history"}, "--history and --limit used together"},
	} {
		t.Run("refuses "+strings.Join(tc.argv, " "), func(t *testing.T) {
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				t.Errorf("bad status reached the wire: %s %+v", op, fields)
				return nil
			})
			code, out, errout := captureLogCommand(t, tc.argv...)
			if code == 0 || out != "" || !strings.Contains(errout, tc.want) {
				t.Fatalf("exit=%d out=%q err=%q", code, out, errout)
			}
			if len(s.Seen()) != 0 {
				t.Fatalf("bad limit reached the resident: %+v", s.Seen())
			}
		})
	}
}

func TestStatusWaitsAsksTheWindowAndPrintsTheSummary(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "status.read" || fields["waits"] != true {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
		}
		return map[string]any{"ok": true, "now": 1796749100.5, "scope": "all", "waits": map[string]any{
			"since": 1796745600, "until": 1796749200, "window_s": 3600, "window_default_s": 3600,
			"rows": []any{}, "summary": map[string]any{},
		}}
	})
	code, out, errout := captureLogCommand(t, "status", "--waits", "--window-min", "60", "--until", "2026-12-08T17:00:00Z")
	if code != 0 || errout != "" {
		t.Fatalf("code=%d out=%q err=%q", code, out, errout)
	}
	seen := s.Seen()
	if len(seen) != 1 || seen[0].Op != "status.read" {
		t.Fatalf("seen = %+v", seen)
	}
	if seen[0].Fields["waits"] != true || fabd.NumInt(seen[0].Fields["window_s"]) != 3600 || fabd.NumInt(seen[0].Fields["until"]) != 1796749200 {
		t.Fatalf("asked %v", seen[0].Fields)
	}
	if _, named := seen[0].Fields["project"]; named {
		t.Fatalf("no --project asks every project the caller may read: %v", seen[0].Fields)
	}
	for _, want := range []string{"16:00:00Z .. 17:00:00Z, 0 jobs by submit time (scope all)"} {
		if !strings.Contains(out, want) {
			t.Fatalf("output lacks %q:\n%s", want, out)
		}
	}
}

// A --waits read with --json prints the doc whole, and --project names the project on the wire.
func TestStatusWaitsJSONAndProject(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "status.read" || fields["waits"] != true {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
		}
		return map[string]any{"ok": true, "now": 1796749100, "scope": "all", "waits": map[string]any{
			"since": 1796745600, "until": 1796749200, "window_s": 3600, "rows": []any{}, "summary": map[string]any{},
		}}
	})
	code, out, errout := captureLogCommand(t, "status", "--waits", "--json", "--project", "demo")
	if code != 0 || errout != "" {
		t.Fatalf("json: code=%d out=%q err=%q", code, out, errout)
	}
	seen := s.Seen()
	if len(seen) != 1 || seen[0].Fields["project"] != "demo" {
		t.Fatalf("--project names the project: %+v", seen)
	}
	if _, has := seen[0].Fields["window_s"]; has {
		t.Fatalf("no --window-min leaves fabd's read.waits_window_s: %v", seen[0].Fields)
	}
	var doc map[string]any
	if err := json.Unmarshal([]byte(out), &doc); err != nil || doc["scope"] != "all" || doc["waits"] == nil {
		t.Fatalf("json doc %v (%v): %s", doc, err, out)
	}
}

// fab status --pass-overs: fabd's placement pass-over table, summed by rule and node with the longest wait first.
func TestStatusPassOversNamesTheRuleAndNodeJobsWaitedOn(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "status.read" || fields["pass_overs"] != true {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
		}
		return map[string]any{"ok": true, "now": 1796749100, "window_s": 3600, "scope": "all", "pass_overs": map[string]any{
			"rows": []any{
				map[string]any{"job": "job_a", "rule": "insufficient_cores", "host": "n001", "first_ms": 1_000_000, "last_ms": 1_030_000},
				map[string]any{"job": "job_a", "rule": "disk_blocked", "host": "n002", "first_ms": 1_000_000, "last_ms": 1_060_000},
				map[string]any{"job": "job_b", "rule": "disk_blocked", "host": "n002", "first_ms": 1_000_000, "last_ms": 1_090_000},
			},
		}}
	})
	code, out, errout := captureLogCommand(t, "status", "--pass-overs", "--window-min", "60")
	if code != 0 || errout != "" {
		t.Fatalf("code=%d out=%q err=%q", code, out, errout)
	}
	seen := s.Seen()
	if len(seen) != 1 || seen[0].Fields["pass_overs"] != true || fabd.NumInt(seen[0].Fields["window_s"]) != 3600 {
		t.Fatalf("asked %+v", seen)
	}
	want := "fab status --pass-overs: 3 stretches of waiting in the last 3600 s (scope all); a job waits on several nodes at once\n" +
		"      2.5 min  disk_blocked                 n002       2 jobs\n" +
		"      0.5 min  insufficient_cores           n001       1 jobs\n"
	if !strings.HasSuffix(out, want) {
		t.Fatalf("got:\n%s\nwant the end:\n%s", out, want)
	}
}

// The refusals land before the wire: --pass-overs with --waits, a bare --window-min, a zero or unreadable
// window, an unreadable --until, and a stray positional beside --pass-overs.
func TestStatusWindowReadsRefuseBadFlagsBeforeCallingFabd(t *testing.T) {
	for _, tc := range []struct {
		argv []string
		want string
	}{
		{[]string{"status", "--pass-overs", "--waits"}, "--pass-overs takes only"},
		{[]string{"status", "--window-min", "60"}, "--window-min and --until go with --waits"},
		{[]string{"status", "--waits", "--window-min", "0"}, "--window-min needs"},
		{[]string{"status", "--waits", "--window-min", "x"}, "--window-min needs"},
		{[]string{"status", "--waits", "--until", "yesterday"}, "--until needs"},
		{[]string{"status", "--pass-overs", "stray"}, "--pass-overs takes only"},
		{[]string{"status", "--waits", "--live"}, "--waits does not take"},
		{[]string{"status", "--waits", "--job", "job_0123456789abcdef01234567"}, "--waits does not take"},
		{[]string{"status", "--waits", "--job=job_0123456789abcdef01234567"}, "--waits does not take"},
		// A flag this arm does not take is refused, never dropped: --window-mins (a misspelling of
		// --window-min) used to be dropped, so the read answered for the default window with exit 0.
		{[]string{"status", "--waits", "--window-mins", "1440"}, "--waits does not take"},
	} {
		t.Run(strings.Join(tc.argv, " "), func(t *testing.T) {
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				t.Errorf("a bad status read reached the wire: %s %+v", op, fields)
				return nil
			})
			code, out, errout := captureLogCommand(t, tc.argv...)
			if code == 0 || out != "" || !strings.Contains(errout, tc.want) {
				t.Fatalf("exit=%d out=%q err=%q", code, out, errout)
			}
			if len(s.Seen()) != 0 {
				t.Fatalf("bad status reached the resident: %+v", s.Seen())
			}
		})
	}
}

// `fab job log JOB --offset N [--bytes M]` pages the node's whole log file (job.log node:true), the
// same requests and bytes as client.py's _print_node_log; `--size` prints the file's bytes.
func TestJobLogNodeWindow(t *testing.T) {
	file := []byte("0123456789abcdef")
	page := func(fields map[string]any) map[string]any {
		offset := int(fields["offset"].(float64))
		end := min(offset+3, len(file)) // the resident's read.page_bytes, here 3
		if l, ok := fields["limit"].(float64); ok {
			end = min(end, offset+int(l))
		}
		end = max(end, offset)
		return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString(file[min(offset, len(file)):min(end, len(file))]),
			"offset": offset, "next": offset + max(0, min(end, len(file))-offset), "size": len(file), "eof": end >= len(file)}
	}
	for _, tc := range []struct {
		argv []string
		want string
		asks int
	}{
		{[]string{"--offset", "2"}, string(file[2:]), 5},
		{[]string{"--offset", "1", "--bytes", "5"}, string(file[1:6]), 2},
		{[]string{"--offset", "99"}, "", 1},
		{[]string{"--size"}, "16\n", 1},
	} {
		t.Run(strings.Join(tc.argv, " "), func(t *testing.T) {
			s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
				if op != "job.log" || fields["node"] != true {
					t.Fatalf("asked %s %v", op, fields)
				}
				return page(fields)
			})
			code, out, _ := captureLogCommand(t, append([]string{"job", "log", "job_1"}, tc.argv...)...)
			if code != 0 || out != tc.want {
				t.Fatalf("exit %d out %q, want %q", code, out, tc.want)
			}
			if got := len(s.Seen()); got != tc.asks {
				t.Fatalf("%d job.log asks, want %d: %+v", got, tc.asks, s.Seen())
			}
		})
	}
	for _, argv := range [][]string{{"--offset", "-1"}, {"--offset", "x"}, {"--bytes", "-2"}, {"--size", "--bytes", "3"}} {
		setupEnv(t, func(op string, fields map[string]any) map[string]any {
			t.Fatalf("a bad window reached the resident: %s %v", op, fields)
			return nil
		})
		if code, _, _ := captureLogCommand(t, append([]string{"job", "log", "job_1"}, argv...)...); code != 1 {
			t.Fatalf("%v exit %d, want 1", argv, code)
		}
	}
}

// The plain log names the earlier attempts, --attempt prints one of them in every form of the read, and a fabd
// that does not know the field is an error, never the wrong attempt's log.
func TestJobLogReadsAnEarlierAttempt(t *testing.T) {
	old := false // a fabd from before the field
	logs := map[string]string{"att_1": "ten hours\n", "att_2": "again\n"}
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.log" {
			return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_1", "state": "SUCCEEDED", "terminal": true}}
		}
		attempt, _ := fields["attempt"].(string)
		reply := map[string]any{"ok": true, "eof": true}
		if old || attempt == "" {
			attempt = "att_2"
		}
		if !old {
			reply["attempt"], reply["earlier_attempts"] = attempt, []any{"att_1"}
		}
		text := logs[attempt]
		reply["text"], reply["next"], reply["size"] = base64.StdEncoding.EncodeToString([]byte(text)), len(text), len(text)
		return reply
	})
	for _, tc := range []struct {
		argv []string
		out  string
		says string
	}{
		{nil, logs["att_2"], "att_1 (fab job log job_1 --attempt att_1)"},
		{[]string{"--attempt", "att_1"}, logs["att_1"], ""},
		{[]string{"--attempt", "att_1", "--offset", "0"}, logs["att_1"], ""},
		{[]string{"--attempt", "att_1", "--size"}, "10\n", ""},
	} {
		code, out, errout := captureLogCommand(t, append([]string{"job", "log", "job_1"}, tc.argv...)...)
		if code != 0 || out != tc.out || !strings.Contains(errout, tc.says) || tc.says == "" && errout != "" {
			t.Errorf("%v: exit %d out %q err %q", tc.argv, code, out, errout)
		}
	}
	old = true
	if code, out, errout := captureLogCommand(t, "job", "log", "job_1", "--attempt", "att_1"); code == 0 || out != "" || !strings.Contains(errout, "att_1") {
		t.Errorf("an older fabd: exit %d out %q err %q", code, out, errout)
	}
}
