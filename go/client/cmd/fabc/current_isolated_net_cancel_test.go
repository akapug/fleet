package main

import (
	"reflect"
	"strings"
	"sync"
	"syscall"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

// --isolated-network none rides the native submit as isolated_network; with no flag the request carries no field (the old
// client's request, byte for byte), and any other word refuses before anything is sent.
func submittedFields(t *testing.T, flags ...string) (map[string]any, int) {
	t.Helper()
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_net", project: "proj_env"}
	s := setupEnv(t, c.handle)
	argv := append([]string{"test", "--repo", repo, "--quiet", "--detach"}, flags...)
	code := run(append(argv, "--", "true"))
	for _, request := range s.Seen() {
		if request.Op == "job.submit" {
			return request.Fields, code
		}
	}
	return nil, code
}

func TestIsolatedNetworkNoneReachesNativeSubmit(t *testing.T) {
	fields, code := submittedFields(t, "--isolated-network", "none")
	if code != 0 || fields == nil {
		t.Fatalf("exit=%d fields=%v", code, fields)
	}
	if fields["isolated_network"] != "none" {
		t.Fatalf("isolated_network=%v", fields["isolated_network"])
	}
}

func TestNoIsolatedNetworkSendsNoField(t *testing.T) {
	fields, code := submittedFields(t)
	if code != 0 || fields == nil {
		t.Fatalf("exit=%d fields=%v", code, fields)
	}
	if value, present := fields["isolated_network"]; present {
		t.Fatalf("a submit without the flag carried isolated_network=%v", value)
	}
}

func TestIsolatedNetworkRefusesAnyWordButNone(t *testing.T) {
	for _, word := range []string{"shared", "", "host"} {
		fields, code := submittedFields(t, "--isolated-network", word)
		if code != 1 || fields != nil {
			t.Fatalf("--isolated-network %q: exit=%d submitted=%v", word, code, fields)
		}
	}
}

func TestJobCancelCarriesCallerAttributionAndReason(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-alpha")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "sess-123")
	var seen []map[string]any
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "job.cancel" {
			seen = append(seen, fields)
			return map[string]any{"ok": true, "state": "CANCEL_REQUESTED"}
		}
		return map[string]any{"ok": false, "error": "UNEXPECTED", "detail": op}
	})
	_ = s

	if code := run([]string{"job", "cancel", "job_attr", "--reason", "stale duplicate"}); code != 0 {
		t.Fatalf("fab job cancel --reason exited %d, want 0", code)
	}
	if len(seen) != 1 {
		t.Fatalf("seen=%d cancels, want 1", len(seen))
	}
	wantBy := map[string]any{"seat": "seat-alpha", "session": "sess-123"}
	if !reflect.DeepEqual(seen[0]["by"], wantBy) {
		t.Fatalf("by=%v, want %v", seen[0]["by"], wantBy)
	}
	if seen[0]["reason"] != "stale duplicate" {
		t.Fatalf("reason=%v, want %q", seen[0]["reason"], "stale duplicate")
	}

	// Without --reason, by is still carried and reason is omitted (never invented).
	if code := run([]string{"job", "cancel", "job_attr"}); code != 0 {
		t.Fatalf("fab job cancel without --reason exited %d, want 0", code)
	}
	if len(seen) != 2 {
		t.Fatalf("seen=%d cancels, want 2", len(seen))
	}
	if !reflect.DeepEqual(seen[1]["by"], wantBy) {
		t.Fatalf("second cancel by=%v, want %v", seen[1]["by"], wantBy)
	}
	if _, hasReason := seen[1]["reason"]; hasReason {
		t.Fatalf("cancel without --reason still sent reason=%v", seen[1]["reason"])
	}

	// Without seat/session env, by is omitted.
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	if code := run([]string{"job", "cancel", "job_attr"}); code != 0 {
		t.Fatalf("fab job cancel without env exited %d, want 0", code)
	}
	if len(seen) != 3 {
		t.Fatalf("seen=%d cancels, want 3", len(seen))
	}
	if _, hasBy := seen[2]["by"]; hasBy {
		t.Fatalf("cancel without seat/session env still sent by=%v", seen[2]["by"])
	}
}

func TestSignalCancelCarriesCallerAttributionAndSignalReason(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-alpha")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "sess-sig")
	repo := makeGitRepo(t)
	c := &canned{t: t, jobID: "job_sig_attr", project: "proj_env"}
	var mu sync.Mutex
	signalled, cancelled := false, false
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		mu.Lock()
		defer mu.Unlock()
		switch op {
		case "job.wait":
			if !signalled {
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
	saved := endShared
	endShared = func() {}
	t.Cleanup(func() { endShared = saved })

	code := run([]string{"test", "--repo", repo, "--quiet", "--key", "fabc-sig-attr", "--cancel-on-exit", "--", "true"})
	if code != exitCancelled {
		t.Fatalf("exit=%d, want %d", code, exitCancelled)
	}
	var cancel map[string]any
	for _, r := range s.Seen() {
		if r.Op == "job.cancel" {
			cancel = r.Fields
		}
	}
	if cancel == nil {
		t.Fatal("expected job.cancel RPC on SIGTERM with --cancel-on-exit")
	}
	wantBy := map[string]any{"seat": "seat-alpha", "session": "sess-sig"}
	if !reflect.DeepEqual(cancel["by"], wantBy) {
		t.Fatalf("signal cancel by=%v, want %v", cancel["by"], wantBy)
	}
	reason, _ := cancel["reason"].(string)
	if !strings.Contains(reason, "cancel on exit") {
		t.Fatalf("signal cancel reason=%q, want signal cancel-on-exit text", reason)
	}
}
