package main

import (
	"strings"
	"testing"
)

func TestJobShowAndState(t *testing.T) {
	setupEnv(t, (&canned{t: t, jobID: "job_14790", project: "proj_env"}).handle)

	// show prints the record get prints.
	for _, argv := range [][]string{
		{"job", "show", "job_14790"},
		{"job", "get", "job_14790"},
	} {
		code, out, stderr := captureLogCommand(t, argv...)
		if code != 0 || !strings.Contains(out, "job_14790") || stderr != "" {
			t.Errorf("%q: code=%d out=%q err=%q", argv, code, out, stderr)
		}
	}

	// state prints the one word, and nothing else.
	code, out, stderr := captureLogCommand(t, "job", "state", "job_14790")
	if code != 0 || strings.TrimSpace(out) != "SUCCEEDED" || stderr != "" {
		t.Errorf("job state: code=%d out=%q err=%q", code, out, stderr)
	}

	// --json is a no-op the read accepts: the record is JSON already (rust/crates/fleetd-gates/src/land/pushtests/
	// job.rs asks `fab job get JOB --json`). Every other word is still refused by name.
	code, out, stderr = captureLogCommand(t, "job", "get", "job_14790", "--json")
	if code != 0 || !strings.Contains(out, "job_14790") || stderr != "" {
		t.Errorf("job get --json: code=%d out=%q err=%q", code, out, stderr)
	}
	code, _, stderr = captureLogCommand(t, "job", "get", "job_14790", "--bogus")
	if code == 0 || !strings.Contains(stderr, "unknown argument(s)") {
		t.Errorf("job get --bogus: code=%d err=%q", code, stderr)
	}

	// A job verb the client does not serve is still refused, by the same word as before.
	code, _, stderr = captureLogCommand(t, "job", "nosuchverb", "job_14790")
	if code == 0 || !strings.Contains(stderr, "unknown verb") {
		t.Errorf("job nosuchverb: code=%d err=%q", code, stderr)
	}
}

func TestJobStatusOfARunningJobNamesTheWait(t *testing.T) {
	for _, ended := range []bool{false, true} {
		setupEnv(t, func(string, map[string]any) map[string]any {
			return map[string]any{"ok": true, "job": map[string]any{"job_id": "job_15998", "terminal": ended}}
		})
		code, out, _ := captureLogCommand(t, "job", "status", "job_15998")
		if code != 0 || strings.Contains(out, "fab job wait job_15998") == ended {
			t.Errorf("terminal=%v: code=%d out=%q", ended, code, out)
		}
	}
}
