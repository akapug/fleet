package main

import (
	"os/exec"
	"strings"
	"sync"
	"syscall"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/fabdtest"
)

// A signalled client asks fabd to cancel the job it holds, follows it to its end and prints its log.
func TestRunTestSignalCancelsItsJobAndPrintsItsLog(t *testing.T) {
	runTestSignalCancellation(t, true)
}

func TestEnvironmentCancellationIntentWithoutNewFlag(t *testing.T) {
	t.Setenv("FAB_CANCEL_ON_EXIT", "1")
	runTestSignalCancellation(t, false)
}

func runTestSignalCancellation(t *testing.T, useFlag bool) {
	t.Helper()
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_sig", project: "proj_env"}
	var mu sync.Mutex
	signalled, cancelled := false, false
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		mu.Lock()
		defer mu.Unlock()
		switch op {
		case "job.wait":
			if !signalled {
				// The client is following: the budget's TERM arrives now.
				signalled = true
				if err := syscall.Kill(syscall.Getpid(), syscall.SIGTERM); err != nil {
					t.Errorf("kill: %v", err)
				}
				return map[string]any{"ok": true, "job": fabdtest.Job("RUNNING",
					map[string]any{"job_id": fields["job"], "revision": 1, "terminal": false})}
			}
			if cancelled {
				return map[string]any{"ok": true, "job": fabdtest.Job("CANCELLED",
					map[string]any{"job_id": fields["job"], "revision": 3, "exit_code": nil})}
			}
			return map[string]any{"ok": true, "job": fabdtest.Job("CANCEL_REQUESTED",
				map[string]any{"job_id": fields["job"], "revision": 2, "terminal": false})}
		case "job.cancel":
			cancelled = true
			return map[string]any{"ok": true, "state": "CANCEL_REQUESTED"}
		}
		return c.handle(op, fields)
	})
	argv := []string{"test", "--repo", repo, "--quiet", "--key", "fabc-sig"}
	if useFlag {
		argv = append(argv, "--cancel-on-exit")
	}
	code := run(append(argv, "--", "true"))
	if code != fabd.ExitCancelled {
		t.Fatalf("fab test exit = %d, want %d (the cancelled job's)", code, fabd.ExitCancelled)
	}
	var cancel map[string]any
	logged := false
	for _, r := range s.Seen() {
		switch r.Op {
		case "job.submit":
			if _, present := r.Fields["keep_on_loss"]; present {
				t.Fatal("bounded caller sent a custody extension that old servers refuse")
			}
		case "job.cancel":
			cancel = r.Fields
		case "job.log":
			logged = true
		}
	}
	if cancel == nil {
		t.Fatal("the signal sent no job.cancel: the job would run on with nobody reading it")
	}
	if cancel["job"] != "job_sig" || cancel["key"] != "signal-fabc-sig" {
		t.Fatalf("cancel fields = %v", cancel)
	}
	if !logged {
		t.Fatal("the cancelled job's log was never read: the caller sees no module it finished")
	}
}

func TestRunTestCarrierRefRidesBesideTheSnapshot(t *testing.T) {
	repo := makeGitRepo(t)
	head := gitOut(t, repo, "rev-parse", "HEAD")
	c := &canned{t: t, jobID: "job_carry", project: "proj_env"}
	s := setupEnv(t, c.handle)
	dst := "refs/fab/source-" + head
	if code := run([]string{"test", "--repo", repo, "--quiet", "--key", "k-carry", "--ref", "+" + head + ":" + dst, "--", "true"}); code != 0 {
		t.Fatalf("fab test exit = %d", code)
	}
	var submit map[string]any
	checked := 0
	for _, r := range s.Seen() {
		switch r.Op {
		case "job.submit":
			submit = r.Fields
		case "source.check":
			checked++
		}
	}
	if submit == nil {
		t.Fatal("no job.submit")
	}
	if submit["tip"] != head {
		t.Fatalf("tip = %v, want the checkout's HEAD %s", submit["tip"], head)
	}
	rows, _ := submit["carry"].([]any)
	if len(rows) != 1 {
		t.Fatalf("carry = %v, want one row", submit["carry"])
	}
	row, _ := rows[0].(map[string]any)
	if row["commit"] != head || row["ref"] != dst {
		t.Fatalf("carry row = %v", row)
	}
	if checked != 2 {
		t.Fatalf("source.check calls = %d, want 2 (the tip and the carried commit)", checked)
	}
	for _, ref := range []string{"main", head, "+" + head, "+" + head + ":refs/x/../y", "+" + head + ":heads/x"} {
		if _, _, ok := carrierRef(ref); ok {
			t.Fatalf("carrierRef(%q) read a carrier; it names the commit to test", ref)
		}
	}
}

func gitOut(t *testing.T, dir string, args ...string) string {
	t.Helper()
	out, err := exec.Command("git", append([]string{"-C", dir}, args...)...).Output()
	if err != nil {
		t.Fatalf("git %v: %v", args, err)
	}
	return strings.TrimSpace(string(out))
}

// A following client marks its submit attached, so fabd reaps the job once that client is gone its grace (30 min); a
// --detach submit is durable on purpose and never carries it. A bounded caller (--cancel-on-exit) follows too: it leaves
// keep_on_loss out and is still attached, because a client killed outright sends no cancel.
func TestFollowingSubmitIsAttachedAndDetachedIsNot(t *testing.T) {
	for _, row := range []struct {
		flags           []string
		attached, keeps bool
	}{
		{nil, true, true},
		{[]string{"--detach"}, false, true},
		{[]string{"--cancel-on-exit"}, true, false},
		{[]string{"--cancel-on-exit", "--detach"}, false, false},
	} {
		repo := makeGitRepo(t)
		c := &canned{t: t, jobID: "job_custody", project: "proj_env"}
		s := setupEnv(t, c.handle)
		if code := run(append(append([]string{"test", "--repo", repo, "--quiet"}, row.flags...), "--", "true")); code != 0 {
			t.Fatalf("%v exit=%d", row.flags, code)
		}
		found := false
		for _, r := range s.Seen() {
			if r.Op != "job.submit" {
				continue
			}
			found = true
			for field, want := range map[string]bool{"attached": row.attached, "keep_on_loss": row.keeps} {
				if got, present := r.Fields[field]; present != want || (present && got != true) {
					t.Fatalf("%v: %s=%v present=%v, want present=%v", row.flags, field, got, present, want)
				}
			}
		}
		if !found {
			t.Fatalf("%v: no native submit", row.flags)
		}
	}
}

// A fabd from before the clientless reap refuses `attached`: the client submits once more without it (today's custody),
// and any other UNKNOWN_FIELD refusal is not retried.
func TestOlderServerRefusingAttachedGetsOneSubmitWithoutIt(t *testing.T) {
	for _, refused := range []string{"attached", "keep_on_loss"} {
		repo := makeGitRepo(t)
		c := &canned{t: t, jobID: "job_old", project: "proj_env"}
		s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
			if op == "job.submit" {
				if _, present := fields[refused]; present {
					return map[string]any{"ok": false, "error": "UNKNOWN_FIELD", "detail": refused}
				}
			}
			return c.handle(op, fields)
		})
		code := run([]string{"test", "--repo", repo, "--quiet", "--", "true"})
		var submits []map[string]any
		for _, r := range s.Seen() {
			if r.Op == "job.submit" {
				submits = append(submits, r.Fields)
			}
		}
		if refused == "attached" {
			if code != 0 || len(submits) != 2 || submits[0]["attached"] != true {
				t.Fatalf("refused attached: exit=%d submits=%v", code, submits)
			}
			if _, present := submits[1]["attached"]; present || submits[1]["keep_on_loss"] != true {
				t.Fatalf("the retry still carried attached or lost keep_on_loss: %v", submits[1])
			}
		} else if code == 0 || len(submits) != 1 {
			t.Fatalf("refused %s: exit=%d submits=%d, want one refused submit", refused, code, len(submits))
		}
	}
}
