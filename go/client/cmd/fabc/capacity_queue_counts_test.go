package main

import (
	"encoding/json"
	"strings"
	"testing"
)

// fab capacity --json carries fabd's every-project queue counts beside the rows its binding may read: a reader
// bound to a project with nothing waiting still reads the 38 jobs the fleet has waiting.
func TestCapacityJSONCarriesEveryProjectQueueCounts(t *testing.T) {
	setupEnv(t, func(op string, _ map[string]any) map[string]any {
		if op != "capacity.read" {
			t.Fatalf("unexpected op %s", op)
		}
		return map[string]any{
			"ok": true, "now": 1797200000, "scope": "granted",
			"fabd":   map[string]any{"release_commit": "abc123", "policy_digest": "sha256:test"},
			"queued": []any{},
			"nodes": []any{map[string]any{
				"host": "node-a", "state": "UP", "held": false,
				"free":    map[string]any{"cores": 0},
				"running": map[string]any{"jobs": 7, "cores": 40},
			}},
			"shares": map[string]any{"pool_cores": 40, "projects": []any{}},
			"sizes":  []any{},
			"meter":  nil,
			"placement": map[string]any{
				"queued": 30, "placed": 7, "oldest_wait_s": 1200, "pin_waiting": 5, "hard_pinned": 3,
			},
			"unplaced_jobs":        30,
			"queued_oldest_s":      1200,
			"monitor_cycle_health": nil,
		}
	})
	code, out, stderr := captureLogCommand(t, "capacity", "--json")
	if code != 0 {
		t.Fatalf("exit=%d stderr=%s", code, stderr)
	}
	var doc map[string]any
	if err := json.Unmarshal([]byte(strings.TrimSpace(out)), &doc); err != nil {
		t.Fatalf("invalid JSON %q: %v", out, err)
	}
	p, ok := doc["placement"].(map[string]any)
	if !ok || p["queued"] != float64(30) || p["pin_waiting"] != float64(5) || p["hard_pinned"] != float64(3) {
		t.Fatalf("placement counts did not pass through: %#v", doc["placement"])
	}
	if doc["unplaced_jobs"] != float64(30) || doc["queued_oldest_s"] != float64(1200) {
		t.Fatalf("unplaced_jobs/queued_oldest_s did not pass through: %s", out)
	}
	if _, has := doc["monitor_cycle_health"]; has {
		t.Fatalf("a null field stays out: %s", out)
	}
	if _, has := doc["ok"]; has {
		t.Fatalf("ok is the reply's, not the document's: %s", out)
	}
}
