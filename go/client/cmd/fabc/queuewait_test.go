package main

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabdtest"
)

func TestQueuedWaitReportsNativeUpdatesAndTerminalDeparture(t *testing.T) {
	reason := "placement: a CPU pressure 18% exceeds 10%; b claims 24 + ask 24 exceed capacity 44; c is held"
	var waits int
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "job.wait" {
			t.Errorf("unexpected poller: %s", op)
		}
		waits++
		if waits == 1 && fields["seen_revision"] != nil || waits > 1 && fields["seen_revision"] != float64(waits-1) {
			t.Errorf("wait revision %d: %v", waits, fields["seen_revision"])
		}
		if waits > 2 {
			return map[string]any{"ok": true, "job": fabdtest.Job("SUCCEEDED", map[string]any{"job_id": fields["job"], "revision": 3, "queue": nil})}
		}
		detail := reason
		if waits == 2 {
			detail += "; d is interactive"
		}
		return map[string]any{"ok": true, "job": fabdtest.Job("ACCEPTED", map[string]any{"job_id": fields["job"],
			"revision": waits, "terminal": false, "reason": detail,
			"queue": map[string]any{"waited_s": 100, "next_attempt_at": 230, "placement_eta_s": nil}})}
	})
	code, _, stderr := captureLogCommand(t, "job", "wait", "job")
	if code != 0 || waits != 3 {
		t.Fatalf("exit=%d waits=%d stderr=%s", code, waits, stderr)
	}
	for _, want := range []string{reason, "d is interactive", "queued age 100s since submission", "next attempt not before epoch 230", "placement ETA unknown"} {
		if !strings.Contains(stderr, want) {
			t.Fatalf("missing %q in %q", want, stderr)
		}
	}
	lines := strings.Split(strings.TrimSpace(stderr), "\n")
	if len(lines) != 4 || strings.Contains(lines[2], "ETA") || !strings.Contains(lines[2], "SUCCEEDED") || lines[3] != "fab: job job ended: SUCCEEDED, on node_test, exit 0" {
		t.Fatalf("queue evidence survived departure: %q", stderr)
	}
	if len(s.Seen()) != 3 {
		t.Fatalf("unexpected extra requests: %v", s.Seen())
	}
}

func TestWaitDistinguishesJobFailureFromInfrastructureFailure(t *testing.T) {
	for _, tc := range []struct {
		name, class, reason, ending string
		exit, wantExit              int
	}{
		{"job wall", "test", "WALL_EXCEEDED: ran past its 720s wall", "FAILED, on node_test, tree 1e358fd1260a, job failure: WALL_EXCEEDED: ran past its 720s wall", -1, 1},
		{"command exit", "test", "", "FAILED, on node_test, tree 1e358fd1260a, exit 1, job failure", 1, 1},
		{"node loss", "infra", "node lost during execution", "FAILED, on node_test, tree 1e358fd1260a, infra failure: node lost during execution", -1, 1},
		{"compile error", "test", "error[E0599]: no method named `read_view` found (crates/x/y.rs:1:2)", "FAILED, on node_test, tree 1e358fd1260a, exit 101, job failure: error[E0599]: no method named `read_view` found (crates/x/y.rs:1:2)", 101, 101},
	} {
		t.Run(tc.name, func(t *testing.T) {
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				switch op {
				case "job.wait":
					return map[string]any{"ok": true, "job": fabdtest.Job("FAILED", map[string]any{
						"job_id": fields["job"], "failure_class": tc.class, "exit_code": tc.exit, "reason": tc.reason,
						// The box the job ran on, and the tree it ran in 12 signs of its hash.
						"node": "node_test", "tree": "1e358fd1260aaa5522bbcc2dd791a738",
					})}
				case "job.log":
					return map[string]any{"ok": true, "text": "", "next": 0, "eof": true, "total": 0}
				}
				t.Errorf("unexpected op %q", op)
				return map[string]any{"ok": false}
			})
			code, out, stderr := captureLogCommand(t, "job", "wait", "job")
			if code != tc.wantExit || !strings.Contains(out, "job job ended: "+tc.ending) ||
				!strings.Contains(stderr, "fab job log job > FILE") {
				t.Fatalf("exit=%d out=%q stderr=%q; want exit=%d and terminal line %q", code, out, stderr, tc.wantExit, tc.ending)
			}
			if !strings.Contains(out, "tree 1e358fd1260a") {
				t.Fatalf("the end never named the tree that was tested: %q", out)
			}
		})
	}
}

func TestQueuedStatusAndCapacityKeepMissingEvidenceUnknown(t *testing.T) {
	for _, verb := range []string{"status", "capacity"} {
		t.Run(verb, func(t *testing.T) {
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				return map[string]any{"ok": true, "executors": []any{}, "nodes": []any{},
					"queued": []any{map[string]any{"job_id": "job", "kind": "TEST", "seq": nil,
						"cpu_millicores": 24000, "cores": 24, "waited_s": 100, "submitted_by": "seat"}}}
			})
			code, out, stderr := captureLogCommand(t, verb)
			if code != 0 {
				t.Fatalf("exit=%d stderr=%s", code, stderr)
			}
			for _, want := range []string{"seq -", "placement reason unknown", "queued age 100s since submission", "next attempt unknown", "placement ETA unknown"} {
				if !strings.Contains(out, want) {
					t.Fatalf("lost %q in %s", want, out)
				}
			}
		})
	}
}

func TestJobGetAndListKeepQueueMetadata(t *testing.T) {
	doc := map[string]any{"state": "ACCEPTED", "reason": "a is held; b is interactive",
		"resources": map[string]any{"cpu_millicores": 24000, "memory_bytes": 123456},
		"placement": map[string]any{"host": "fixture"},
		"queue":     map[string]any{"waited_s": 100, "next_attempt_at": 230, "placement_eta_s": nil}}
	for _, verb := range []string{"get", "list"} {
		t.Run(verb, func(t *testing.T) {
			setupEnv(t, func(op string, fields map[string]any) map[string]any {
				return map[string]any{"ok": true, "job": doc, "jobs": []any{doc}}
			})
			args := []string{"job", verb}
			if verb == "get" {
				args = append(args, "job")
			}
			code, out, stderr := captureLogCommand(t, args...)
			var decoded any
			if code != 0 || json.Unmarshal([]byte(out), &decoded) != nil {
				t.Fatalf("exit=%d out=%s stderr=%s", code, out, stderr)
			}
			for _, want := range []string{"a is held; b is interactive", "placement_eta_s", "null", "next_attempt_at", "cpu_millicores", "24000"} {
				if !strings.Contains(out, want) {
					t.Fatalf("lost %q in %s", want, out)
				}
			}
		})
	}
}
