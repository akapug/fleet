package main

import (
	"encoding/base64"
	"strings"
	"testing"
)

func TestJobWaitFailedEndsWithFailingLinesNotTheRecord(t *testing.T) {
	const asked = "job_e7756770a2eeefeec362c3ef"
	log := "test a_runner_that_ends_fails_the_call_with_its_words ... FAILED\n" +
		"failures:\n" +
		"---- a_runner_that_ends_fails_the_call_with_its_words stdout ----\n" +
		"thread 'a_runner_that_ends_fails_the_call_with_its_words' (2748) panicked at src/provider/tests/hang_test.rs:149:27:\n" +
		"\nfailures:\n    crate_mod::the_red_one\n\n" +
		"test result: FAILED. 2 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out\n"
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		switch op {
		case "job.wait":
			return map[string]any{"ok": true, "job": map[string]any{
				"job_id": asked, "state": "FAILED", "exit_code": 101, "terminal": true,
				"revision": 2, "failure_class": "test", "node": "node_test",
				"test_summary": "3 tests in a-crate (1 failed)",
			}}
		case "job.log":
			return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString([]byte(log)), "next": len(log), "eof": true, "total": len(log)}
		}
		return map[string]any{"ok": true}
	})
	code, out, stderr := captureLogCommand(t, "job", "wait", asked)
	if code != 101 {
		t.Fatalf("fab job wait exit = %d, want the job's own 101", code)
	}
	if strings.Contains(out, `"argv"`) || strings.Contains(out, `"attempt_history"`) {
		t.Fatalf("the record whole still stands on stdout: %q", out)
	}
	for _, want := range []string{
		"ended: FAILED",
		"a_runner_that_ends_fails_the_call_with_its_words ... FAILED",
		"crate_mod::the_red_one",
		"test result: FAILED. 2 passed; 1 failed",
		"fab job log " + asked + " > FILE",
	} {
		if !strings.Contains(out, want) && !strings.Contains(stderr, want) {
			t.Fatalf("missing %q in stdout=%q stderr=%q", want, out, stderr)
		}
	}
}

// --json still prints the record whole: the criterion's JSON arm is unchanged.
func TestJobWaitFailedJSONStillPrintsTheRecord(t *testing.T) {
	const asked = "job_e7756770a2eeefeec362c3ef"
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.wait" {
			return map[string]any{"ok": true}
		}
		return map[string]any{"ok": true, "job": map[string]any{
			"job_id": asked, "state": "FAILED", "exit_code": 101, "terminal": true,
			"revision": 2, "node": "node_test", "argv": []any{"cargo", "test"},
		}}
	})
	code, out, stderr := captureLogCommand(t, "job", "wait", asked, "--json")
	if code != 101 {
		t.Fatalf("fab job wait --json exit = %d, want the job's own 101", code)
	}
	if !strings.Contains(out, `"argv"`) || !strings.Contains(out, `"state": "FAILED"`) {
		t.Fatalf("--json must still print the record: %q (stderr=%q)", out, stderr)
	}
}
