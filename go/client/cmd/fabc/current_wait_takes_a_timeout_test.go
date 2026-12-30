package main

import (
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabdtest"
)

// TestWaitTakesATimeoutAndEndsOnIt: `fab job wait JOB --timeout SECONDS` ends the wait there with exit 124 and the
// one line naming the last observed state, and each job.wait it sends asks the deadline's window, never the 30 s default.
// A job that ends first still exits with its result.
func TestWaitTakesATimeoutAndEndsOnIt(t *testing.T) {
	var asked []int64
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.wait" {
			ms := fabd.NumInt(fields["timeout_ms"])
			asked = append(asked, ms)
			time.Sleep(time.Duration(ms) * time.Millisecond)
			return map[string]any{"ok": true, "job": fabdtest.Job("RUNNING",
				map[string]any{"job_id": "job_x", "terminal": false, "revision": len(asked)})}
		}
		return map[string]any{"ok": true}
	})
	fabdtest.Env(t, s, "p", "r")
	said, code := captureStderr(t, []string{"job", "wait", "job_x", "--timeout", "1"})
	if code != 124 {
		t.Fatalf("wait --timeout 1 on a running job: exit %d, want 124 (stderr %q)", code, said)
	}
	// The follow prints its state lines as it polls; the cure adds the one line naming the last observed state.
	if strings.Count(said, "last observed state: RUNNING") != 1 {
		t.Fatalf("wait --timeout 1: stderr %q, want the one line naming the last observed state", said)
	}
	if !strings.Contains(said, "--timeout 1") {
		t.Fatalf("wait --timeout 1: stderr %q, want it to name --timeout", said)
	}
	if len(asked) == 0 {
		t.Fatal("wait --timeout 1 sent no job.wait: the timeout was never asked")
	}
	for _, ms := range asked {
		if ms <= 0 || ms > 1000 {
			t.Fatalf("job.wait asked timeout_ms %d, want the deadline's window (at most 1000)", ms)
		}
	}
}

// TestWaitEndsFirstOnAnEndedJob: a job that ends before the deadline still exits with its result; the deadline ends
// only a wait whose job has not ended.
func TestWaitEndsFirstOnAnEndedJob(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", map[string]any{"job_id": "job_x", "revision": 1})}
	})
	fabdtest.Env(t, s, "p", "r")
	if _, code := captureStderr(t, []string{"job", "wait", "job_x", "--timeout", "30"}); code != 0 {
		t.Fatalf("wait --timeout 30 on an ended job: exit %d, want 0", code)
	}
}

func TestWaitTakesAnOptionBeforeOrAfterTheJob(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", map[string]any{"job_id": "job_x", "revision": 1})}
	})
	fabdtest.Env(t, s, "p", "r")
	// --json before the job gives the same record as after it: both print the job whole.
	for _, argv := range [][]string{
		{"job", "wait", "--json", "--project", "p", "job_x"},
		{"job", "wait", "job_x", "--json"},
	} {
		if _, code := captureStderr(t, argv); code != 0 {
			t.Fatalf("%v: exit %d, want 0", argv, code)
		}
	}
	// A call with no job exits 2 with its usage line, not 1.
	said, code := captureStderr(t, []string{"job", "wait"})
	if code != 2 {
		t.Fatalf("wait with no job: exit %d, want 2 (stderr %q)", code, said)
	}
	if !strings.Contains(said, "name a job") || !strings.Contains(said, "usage: fab job") {
		t.Fatalf("wait with no job: stderr %q, want it to say name a job and its usage line", said)
	}
}

// TestWaitTimeoutRefusesWhatItCannotRead: --timeout with no value, and one that is not a number of seconds above 0.
func TestWaitTimeoutRefusesWhatItCannotRead(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true}
	})
	fabdtest.Env(t, s, "p", "r")
	for _, tc := range []struct{ argv, says []string }{
		{[]string{"job", "wait", "job_x", "--timeout"}, []string{"--timeout needs a value"}},
		{[]string{"job", "wait", "job_x", "--timeout", "x"}, []string{"--timeout is a number of seconds above 0"}},
		{[]string{"job", "wait", "job_x", "--timeout", "0"}, []string{"--timeout is a number of seconds above 0"}},
		{[]string{"job", "wait", "job_x", "--timeout", "1", "--nope"}, []string{"unknown argument(s): --nope"}},
	} {
		said, code := captureStderr(t, tc.argv)
		if code != 1 {
			t.Errorf("%v: exit %d, want 1 (stderr %q)", tc.argv, code, said)
		}
		for _, want := range tc.says {
			if !strings.Contains(said, want) {
				t.Errorf("%v: stderr %q, want it to say %q", tc.argv, said, want)
			}
		}
	}
}

// TestJobVerbsRefuseAnOptionTheyDoNotKnow: every fab job verb refuses an option it does not read, by name.
func TestJobVerbsRefuseAnOptionTheyDoNotKnow(t *testing.T) {
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true}
	})
	fabdtest.Env(t, s, "p", "r")
	for _, tc := range []struct {
		argv []string
		says string
	}{
		{[]string{"job", "get", "job_x", "--nope"}, "fab job get: unknown argument(s): --nope"},
		{[]string{"job", "wait", "job_x", "--nope"}, "fab job wait: unknown argument(s): --nope"},
		{[]string{"job", "log", "job_x", "--nope"}, "fab job log: unknown argument(s): --nope"},
		{[]string{"job", "cancel", "job_x", "--nope"}, "fab job cancel: unknown argument(s): --nope"},
		{[]string{"job", "resize", "job_x", "--cores", "2", "--nope"}, "fab job resize: unknown argument(s): --nope"},
		{[]string{"job", "reconcile", "job_x", "--nope"}, "fab job reconcile: unknown argument(s): --nope"},
		{[]string{"job", "artifacts", "job_x", "--nope"}, "fab job artifacts: unknown argument(s): --nope"},
		{[]string{"job", "top", "job_x", "--nope"}, "fab job top: unknown argument(s): --nope"},
	} {
		said, code := captureStderr(t, tc.argv)
		if code != 1 || !strings.Contains(said, tc.says) {
			t.Errorf("%v: exit %d, stderr %q, want 1 and %q", tc.argv, code, said, tc.says)
		}
	}
}

// TestJobHelpSaysWaitTakesATimeout: the help says `fab job wait JOB [--timeout SECONDS]` ends with exit 124 and one
// line that the job still runs.
func TestJobHelpSaysWaitTakesATimeout(t *testing.T) {
	code, out, _ := captureStdoutStderr(t, func() int { return run([]string{"job", "--help"}) })
	if code != 0 || !strings.Contains(out, "fab job wait JOB [--timeout SECONDS]") || !strings.Contains(out, "exit 124") {
		t.Fatalf("fab job --help: exit %d:\n%s\nwant it to say wait takes --timeout SECONDS and ends with exit 124", code, out)
	}
}

func TestAJobWordOfAnotherProgramNamesTheVerbThatDoesIt(t *testing.T) {
	asked := 0
	s := fabdtest.New(t, func(op string, fields map[string]any) map[string]any {
		if strings.HasPrefix(op, "job.") {
			asked++
		}
		return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", map[string]any{"job_id": "job_x", "revision": 1})}
	})
	fabdtest.Env(t, s, "p", "r")
	for typed, want := range map[string]string{
		"logs job_x":            "`fab job log job_x`",
		"logs job_x --offset 5": "`fab job log job_x --offset 5`",
		"logs":                  "`fab job log JOB`",
		"artifact job_x":        "`fab job artifacts job_x`",
		"files job_x":           "`fab job artifacts job_x`",
		"view job_x":            "`fab job show job_x`",
		"why job_x":             "`fab job show job_x`",
		"stop job_x":            "`fab job cancel job_x`",
		"run -- cargo build":    "`fab test -- cargo build`",
		"submit":                "`fab test`",
		"ls":                    "`fab job list`",
	} {
		said, code := captureStderr(t, append([]string{"job"}, strings.Fields(typed)...))
		if code != 2 || !strings.Contains(said, want) || strings.Contains(said, "name a job") {
			t.Errorf("fab job %s: want exit 2 and %s, got %d %q", typed, want, code, said)
		}
	}
	// A word nobody knows keeps its answer, and the verbs there are keep theirs.
	if said, code := captureStderr(t, []string{"job", "bogus", "job_x"}); code == 0 || !strings.Contains(said, "unknown verb") {
		t.Errorf("bogus: %d %q", code, said)
	}
	if asked != 0 {
		t.Errorf("%d question(s) went out for a word that is no verb", asked)
	}
}
