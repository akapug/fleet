package main

import (
	"strings"
	"testing"
)

func TestCurrentCapacityShowsNoSlotFigure(t *testing.T) {
	setupEnv(t, func(op string, _ map[string]any) map[string]any {
		if op != "capacity.read" {
			t.Fatalf("unexpected op %s", op)
		}
		return map[string]any{"ok": true, "queued": []any{}, "nodes": []any{map[string]any{
			"host": "node-b", "state": "UP", "held": false, "free": map[string]any{"cores": 12},
			"running": map[string]any{"jobs": 1, "cores": 4}, "probe": map[string]any{"load": 3},
			"load_source": "proc_stat", "sample_age_s": 2, "reserve_cores": 2, "budget_cores": 30}}}
	})
	code, out, stderr := captureLogCommand(t, "capacity")
	if code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, stderr)
	}
	if strings.Contains(out, "SLOTS") || strings.Contains(out, "slots=") || strings.Contains(out, "slot headroom") {
		t.Fatalf("capacity prints a slot figure current fabd never sends:\n%s", out)
	}
	if !strings.Contains(out, "  node-b reserve=2 budget=30\n") {
		t.Fatalf("node line lost reserve= or budget=:\n%s", out)
	}
	for _, line := range strings.Split(out, "\n") {
		if strings.HasPrefix(line, "node-b ") {
			if f := strings.Fields(line); len(f) != 6 || f[2] != "12" || f[3] != "proc_stat@2s" || f[4] != "1/4" {
				t.Fatalf("row is not NODE STATE FREE-CORES CPU-SOURCE RUNNING QUEUED: %q", line)
			}
			return
		}
	}
	t.Fatalf("no node-b row:\n%s", out)
}
