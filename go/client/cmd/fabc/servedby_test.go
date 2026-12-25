package main

import (
	"strings"
	"testing"
)

const servesLogin = "laptop/laptop-box"
const servesPrincipal = "prn_bacbcf9eae8e0cf7fa5a1c46"

func TestStatusRowsNameWhoAJobServes(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "status.read" {
			t.Errorf("unexpected op %s", op)
		}
		return map[string]any{"ok": true, "executors": []any{map[string]any{"executor": "e", "nodes": []any{
			map[string]any{"node": "node-a",
				"finished": map[string]any{"total": 0, "by_exit": map[string]any{}, "limit": 0},
				"rows":     []any{},
				"inflight": []any{
					map[string]any{"state": "RUNNING", "job_id": "job_named", "age_s": 10.0, "cpu_millicores": 4000.0,
						"submitted_by": servesLogin,
						"serves":       map[string]any{"seat": "seat-a", "lane": "lane-a"}},
					map[string]any{"state": "RUNNING", "job_id": "job_unnamed", "age_s": 11.0, "cpu_millicores": 4000.0,
						"submitted_by": servesPrincipal},
				},
			},
		}}}, "queued": []any{
			map[string]any{"seq": 1.0, "job_id": "job_q", "kind": "TEST", "cpu_millicores": 4000.0, "waited_s": 5.0,
				"submitted_by": servesLogin, "serves": map[string]any{"seat": "seat-b"}},
			map[string]any{"seq": 2.0, "job_id": "job_q2", "kind": "TEST", "cpu_millicores": 4000.0, "waited_s": 6.0,
				"submitted_by": servesPrincipal},
		}}
	})
	code, out, stderr := captureLogCommand(t, "status")
	if code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, stderr)
	}
	for _, want := range []string{"seat-a/lane-a", "seat-b", "unnamed"} {
		if !strings.Contains(out, want) {
			t.Fatalf("missing %q in %s", want, out)
		}
	}
	for _, credential := range []string{servesLogin, servesPrincipal} {
		if strings.Contains(out, credential) {
			t.Fatalf("printed the submitter's credential %q in %s", credential, out)
		}
	}
}

func TestNodesNameWhoTheirJobsServe(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "node.list" {
			t.Errorf("unexpected op %s", op)
		}
		return map[string]any{"ok": true, "nodes": []any{
			map[string]any{"node": "node-a", "up": true, "jobs": 2.0,
				"serves": []any{"seat-a/lane-a", "unnamed"}},
			map[string]any{"node": "node-b", "up": true, "jobs": 0.0},
		}}
	})
	code, out, stderr := captureLogCommand(t, "nodes")
	if code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, stderr)
	}
	if !strings.Contains(out, "SERVES") {
		t.Fatalf("no SERVES column in %s", out)
	}
	for _, want := range []string{"seat-a/lane-a", "unnamed", "node-b"} {
		if !strings.Contains(out, want) {
			t.Fatalf("missing %q in %s", want, out)
		}
	}
	if strings.Contains(out, servesLogin) || strings.Contains(out, servesPrincipal) {
		t.Fatalf("printed a submitter credential in %s", out)
	}
}
