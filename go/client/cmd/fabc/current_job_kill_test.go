package main

import (
	"strings"
	"testing"
)

func TestJobKillIsCancelAndHoldsToTheEnd(t *testing.T) {
	setupEnv(t, (&canned{t: t, jobID: "job_14953", project: "proj_env"}).handle)

	// kill prints the cancel state and exits zero. (Cancel prints its key on stderr by design, so stderr is not empty.)
	code, out, _ := captureLogCommand(t, "job", "kill", "job_14953")
	if code != 0 || !strings.Contains(out, "CANCELLED") {
		t.Errorf("job kill: code=%d out=%q", code, out)
	}

	// A job verb the client does not serve is still refused by the same word.
	code, _, stderr := captureLogCommand(t, "job", "nosuchverb", "job_14953")
	if code == 0 || !strings.Contains(stderr, "unknown verb") {
		t.Errorf("job nosuchverb: code=%d err=%q", code, stderr)
	}

	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.cancel" {
			return map[string]any{"ok": true, "unchanged": "job job_14953 had already ended: SUCCEEDED, exit 0; nothing was cancelled"}
		}
		return (&canned{t: t, jobID: "job_14953", project: "proj_env"}).handle(op, fields)
	})
	code, out, stderr = captureLogCommand(t, "kill", "job_14953")
	if code == 0 || strings.Contains(out, "SUCCEEDED") || !strings.Contains(stderr, "already ended") {
		t.Errorf("kill of an ended job: code=%d out=%q err=%q", code, out, stderr)
	}
}
