package main

import (
	"encoding/json"
	"strings"
	"testing"
)

func TestCurrentCapacityJSONPassesLandPlacementAndEndedFailures(t *testing.T) {
	for _, include := range []bool{true, false} {
		name := "absent"
		if include {
			name = "present"
		}
		t.Run(name, func(t *testing.T) {
			setupEnv(t, func(op string, _ map[string]any) map[string]any {
				if op != "capacity.read" {
					t.Fatalf("unexpected op %s", op)
				}
				reply := map[string]any{
					"ok":     true,
					"now":    1797200000,
					"scope":  "all",
					"fabd":   map[string]any{"release_commit": "abc123", "policy_digest": "sha256:test"},
					"queued": []any{},
					"nodes": []any{map[string]any{
						"host": "node-a", "state": "UP", "held": false,
						"free":    map[string]any{"cores": 12},
						"running": map[string]any{"jobs": 0, "cores": 0},
					}},
					"shares": map[string]any{"pool_cores": 12, "projects": []any{}},
					"sizes":  []any{},
					"meter":  nil,
				}
				if include {
					reply["land_placement"] = map[string]any{
						"scope":         "all",
						"queued":        1,
						"placed":        2,
						"oldest_wait_s": 90,
					}
					reply["ended_failures"] = map[string]any{
						"window_s":     3600,
						"scope":        "all",
						"ended":        10,
						"succeeded":    7,
						"failed":       2,
						"cancelled":    1,
						"infra_failed": 1,
						"test_failed":  1,
					}
				}
				return reply
			})
			code, out, stderr := captureLogCommand(t, "capacity", "--json")
			if code != 0 {
				t.Fatalf("exit=%d stderr=%s", code, stderr)
			}
			var doc map[string]any
			if err := json.Unmarshal([]byte(strings.TrimSpace(out)), &doc); err != nil {
				t.Fatalf("invalid JSON %q: %v", out, err)
			}
			lpRaw, hasLP := doc["land_placement"]
			efRaw, hasEF := doc["ended_failures"]
			if !include {
				if hasLP || hasEF {
					t.Fatalf("absent reply must omit land_placement and ended_failures, got lp=%v ef=%v", lpRaw, efRaw)
				}
				return
			}
			lp, ok := lpRaw.(map[string]any)
			if !ok || lp["queued"] != float64(1) || lp["placed"] != float64(2) || lp["oldest_wait_s"] != float64(90) {
				t.Fatalf("unexpected land_placement: %#v", lpRaw)
			}
			ef, ok := efRaw.(map[string]any)
			if !ok || ef["window_s"] != float64(3600) || ef["ended"] != float64(10) || ef["infra_failed"] != float64(1) || ef["test_failed"] != float64(1) {
				t.Fatalf("unexpected ended_failures: %#v", efRaw)
			}
		})
	}
}
