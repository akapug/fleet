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
}
