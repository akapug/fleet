package main

import (
	"encoding/base64"
	"os"
	"strings"
	"testing"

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
