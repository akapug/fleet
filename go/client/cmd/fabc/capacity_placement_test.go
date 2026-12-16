package main

import (
	"strings"
	"testing"
)

func TestCapacityLateNamesDaemonAndRetainsOldObservation(t *testing.T) {
	for _, cached := range []bool{false, true} {
		t.Run(map[bool]string{false: "cold", true: "cached"}[cached], func(t *testing.T) {
			setupEnv(t, func(op string, _ map[string]any) map[string]any {
				node := map[string]any{"host": "box", "state": "LATE", "held": false,
					"probe_error": "fabd node probe still pending", "free": map[string]any{"cores": 20, "slots": 3},
					"running": map[string]any{"jobs": 1, "cores": 12}, "slots": 4, "budget_cores": 32}
				if cached {
					node["probe"] = map[string]any{"load": 2.5, "stale_s": 40}
				}
				return map[string]any{"ok": true, "nodes": []any{node}, "queued": []any{}}
			})
			code, out, stderr := captureLogCommand(t, "capacity")
			if code != 0 || !strings.Contains(out, "LATE") || !strings.Contains(out, "fabd node probe still pending") {
				t.Fatalf("exit=%d out=%s stderr=%s", code, out, stderr)
			}
			if cached && (!strings.Contains(out, "load=2.5") || !strings.Contains(out, "age=40s")) {
				t.Fatalf("lost last observed row: %s", out)
			}
		})
	}
}

func TestCapacityCompletedFailureAndRetryAreSeparate(t *testing.T) {
	for _, state := range []string{"NO_ANSWER", "UNREACHABLE"} {
		t.Run(state, func(t *testing.T) {
			setupEnv(t, func(op string, _ map[string]any) map[string]any {
				node := map[string]any{"host": "box", "state": state,
					"probe_error": "completed ssh failure", "probe_pending": true,
					"probe_pending_reason": "fabd: probing node; result pending after 3.0 s",
					"stale_s":              20, "free": map[string]any{}, "running": map[string]any{}}
				return map[string]any{"ok": true, "nodes": []any{node}, "queued": []any{}}
			})
			code, out, stderr := captureLogCommand(t, "capacity")
			if code != 0 || !strings.Contains(out, state) || !strings.Contains(out, "completed ssh failure") ||
				!strings.Contains(out, "fabd: probing node") || strings.Contains(out, "LATE") {
				t.Fatalf("exit=%d out=%s stderr=%s", code, out, stderr)
			}
		})
	}
}

func TestCapacityShowsCPUProvenanceWithoutChangingDiagnosticLoad(t *testing.T) {
	for _, tc := range []struct {
		name, source, unread, cell string
		age                        any
	}{
		{name: "old server", cell: "?"},
		{name: "fresh", source: "proc_stat", age: 0, cell: "proc_stat@0s"},
		{name: "stale", source: "unread", unread: "CPU sample is stale", age: 17.8, cell: "unread@17s"},
		{name: "no sample", source: "unread", unread: "no matching CPU sample", cell: "unread"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			setupEnv(t, func(op string, _ map[string]any) map[string]any {
				if op != "capacity.read" {
					t.Fatalf("unexpected op %s", op)
				}
				node := map[string]any{"host": "box", "state": "UP", "held": false,
					"free":    map[string]any{"cores": 4, "slots": 3},
					"running": map[string]any{"jobs": 1, "cores": 12},
					"probe":   map[string]any{"load": 40.5}, "slots": 4, "reserve_cores": 0, "budget_cores": 32}
				if tc.source != "" {
					node["load_source"], node["sample_age_s"], node["unread_reason"] = tc.source, tc.age, tc.unread
				} else {
					node["placement"] = map[string]any{"free_cores": -2, "age_s": 17}
				}
				return map[string]any{"ok": true, "nodes": []any{node}, "queued": []any{}}
			})
			code, out, stderr := captureLogCommand(t, "capacity")
			if code != 0 || !strings.Contains(out, "CPU-SOURCE") || !strings.Contains(out, "probe load=40.5") ||
				strings.Contains(out, "last placement") || !strings.Contains(out, "not an admission promise") {
				t.Fatalf("exit=%d out=%s stderr=%s", code, out, stderr)
			}
			if tc.unread != "" && !strings.Contains(out, "CPU unread: "+tc.unread) {
				t.Fatalf("missing unread reason: %s", out)
			}
			for _, line := range strings.Split(out, "\n") {
				if strings.HasPrefix(line, "box ") {
					fields := strings.Fields(line)
					if len(fields) > 3 && fields[2] == "4" && fields[3] == tc.cell {
						return
					}
				}
			}
			t.Fatalf("wrong headroom or CPU source (%s): %s", tc.cell, out)
		})
	}
}
