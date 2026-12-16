package main

import (
	"encoding/base64"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// fleet/naive-r8 task 15: `fab job --help`, `fab job help` and `fab job resize --help` printed only "name a job", and
// only a bare `fab job` named resize. Each answers the job help now, on stdout, exit 0, and it lists resize.
func TestJobHelpListsResize(t *testing.T) {
	for _, argv := range [][]string{{"job", "--help"}, {"job", "help"}, {"job", "-h"}, {"job", "resize", "--help"},
		{"job", "get", "--help"}} {
		text, code := captureStdout(t, argv)
		if code != 0 || !strings.Contains(text, "fab job resize JOB --cores N") || !strings.Contains(text, "CPUWeight") {
			t.Fatalf("%v = %q exit %d", argv, text, code)
		}
	}
	if !strings.Contains(helpText, "cancel|resize|artifacts") {
		t.Fatalf("fab --help's job line leaves out resize: %q", helpText)
	}
}

// fleet/643: a help flag must not turn an unknown job subverb into success.
func TestJobHelpRejectsUnknownSubverbAndKeepsLeafPayload(t *testing.T) {
	for _, args := range [][]string{
		{"job", "nosuchverb", "--help"}, {"job", "nosuchverb", "-h"},
		{"job", "nosuchverb", "fixture-job", "--help"},
	} {
		code, out, stderr := captureLogCommand(t, args...)
		if code != 2 || out != "" || !strings.Contains(stderr, "unknown command") || !strings.Contains(stderr, "nosuchverb") {
			t.Errorf("%q: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
	for _, subject := range helpSubjects("job", jobHelp) {
		args := append(strings.Fields(subject), "nosuchverb", "--help")
		if subject == "job" {
			args = []string{"job", "help"}
		}
		code, out, stderr := captureLogCommand(t, args...)
		if code != 0 || !strings.Contains(out, "usage: fab job") || stderr != "" {
			t.Errorf("leaf/payload %q: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
}

// fleet/naive-r8 task 15: `fab log -n` said "still running (DISPATCHED)" while resize refused NOT_RUNNING. A job that has
// not begun to run says so, in fabd's resize refusal's words, and names what to wait for.
func TestLogOfADispatchedJobSaysItIsNotRunningYet(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		switch op {
		case "job.get":
			return map[string]any{"ok": true, "job": fabdtest.Job("DISPATCHED", map[string]any{"terminal": false, "node": "node-c"})}
		case "job.log":
			return map[string]any{"ok": true, "text": base64.StdEncoding.EncodeToString(nil)}
		}
		t.Errorf("unexpected operation %s", op)
		return map[string]any{"ok": false, "error": "UNEXPECTED"}
	})
	code, _, errout := captureLogCommand(t, "log", "job_x", "-n", "10")
	want := "job_x is not running yet (DISPATCHED to node-c: fabd is starting it there); `fab job get job_x` says RUNNING once it runs"
	if code != 0 || !strings.Contains(errout, want) || strings.Contains(errout, "still running") {
		t.Fatalf("exit=%d err=%q", code, errout)
	}
}

// fleet/naive-r8: a preview of a tip already in the target printed a backwards range (target..tip) and asked for a review.
// The class (unchanged.py): fabd answers every write with nothing to do in one line, and the client prints it and exits 0,
// for the preview and the real land alike, with no verb-side special case.
func TestLandPreviewOfATipAlreadyInTheTargetSaysSo(t *testing.T) {
	tip, base := strings.Repeat("a", 40), strings.Repeat("b", 40)
	line := "fab land " + tip + ": already landed (in refs/heads/main at " + base + "): nothing was written and nobody was told"
	for _, words := range [][]string{{"land", "--tip", tip, "--dry-run"}, {"land", "--tip", tip, "--detach"}} {
		setupEnv(t, func(op string, fields map[string]any) map[string]any {
			return map[string]any{"ok": true, "unchanged": line}
		})
		text, code := captureStdout(t, words)
		if code != 0 || strings.TrimSpace(text) != line {
			t.Fatalf("%v = %q exit %d", words, text, code)
		}
	}
}
