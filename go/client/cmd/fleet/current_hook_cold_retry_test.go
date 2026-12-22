package main

import (
	"os"
	"path/filepath"
	"testing"
)

// A cold refusal that proves nothing ran is asked once more on a fresh
// connection inside the caller's own patience (main.go runHook): the front's
// work_saturated says "nothing ran, retry when a call ends", and
// staging:hooks/UserPromptSubmit read "fleet state unread" at 354 ms on the
// weakest gate node (job_a62d99977966a2ab5466ea70) — a fast cold refusal the
// next dial answered. A front that refuses every ask still reads unread,
// once: the retry is bounded, never a loop.
func TestHookColdRefusalIsAskedOnceMore(t *testing.T) {
	state := t.TempDir()
	sockPath, stop := fakeFleetd(t, state, "coldthenanswer")
	out, errOut, rc := runCLI(t, hookStdin,
		"hook", "--sock", sockPath, "--timeout", "8000")
	stop()
	if rc != 0 || out != answered || errOut != "" {
		t.Fatalf("rc=%d stdout=%q stderr=%q; want the retried answer, no unread", rc, out, errOut)
	}
	if _, err := os.Stat(filepath.Join(state, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("an answered retry wrote a counter row (stat err %v)", err)
	}

	// An unspecified refusal is unread — one counter row.
	state2 := t.TempDir()
	sockPath2, stop2 := fakeFleetd(t, state2, "okfalse")
	out2, err2, rc2 := runCLI(t, hookStdin,
		"hook", "--sock", sockPath2, "--timeout", "8000")
	stop2()
	if !isUnread("UserPromptSubmit", out2, err2, rc2) {
		t.Fatalf("rc=%d stdout=%q stderr=%q; want the unread answer", rc2, out2, err2)
	}
	if rows := counterRows(t, state2); len(rows) != 1 || rows[0]["why"] != "hook_unavailable" {
		t.Fatalf("counter after refused retry: %v", rows)
	}
}

func TestHookOnlyRetriesPreBodySheds(t *testing.T) {
	for _, mode := range []string{"hook_deadline", "hook_unavailable", "handler_deadline", "shed"} {
		state := t.TempDir()
		path, stop := fakeFleetd(t, state, mode)
		out, stderr, rc := runCLI(t, hookStdin, "hook", "--sock", path, "--timeout", "8000")
		stop()
		if mode == "shed" {
			if rc != 0 || out != answered || stderr != "" {
				t.Errorf("shed not retried: rc=%d out=%q stderr=%q", rc, out, stderr)
			}
		} else if !isUnread("UserPromptSubmit", out, stderr, rc) {
			t.Errorf("%s replayed: rc=%d out=%q stderr=%q", mode, rc, out, stderr)
		}
	}
}
