package main

import (
	"encoding/json"
	"net"
	"strings"
	"testing"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

func TestCapacityJSONPassesLandPlacementAndEndedFailuresWhenPresent(t *testing.T) {
	for _, include := range []bool{true, false} {
		name := "absent"
		if include {
			name = "present"
		}
		t.Run(name, func(t *testing.T) {
			rootDir := t.TempDir()
			startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
				if fabclient.Str(req["op"]) != "capacity.read" {
					return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
				}
				reply := map[string]any{
					"ok":     true,
					"now":    1797200000,
					"scope":  "all",
					"fabd":   map[string]any{"release_commit": "abc123", "policy_digest": "sha256:test"},
					"nodes":  []any{map[string]any{"host": "n001", "state": "UP", "free": map[string]any{"cores": 8}, "running": map[string]any{"jobs": 0, "cores": 0}}},
					"queued": []any{},
					"shares": map[string]any{"pool_cores": 8, "projects": []any{}},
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
				return reply, true
			})

			code, stdout, stderr := captureRun([]string{"capacity", "--json", "--client-root", rootDir})
			if code != 0 {
				t.Fatalf("capacity --json exit=%d stderr=%q", code, stderr)
			}
			var doc map[string]any
			if err := json.Unmarshal([]byte(strings.TrimSpace(stdout)), &doc); err != nil {
				t.Fatalf("invalid JSON %q: %v", stdout, err)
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
			if !ok || fabclient.NumInt(lp["queued"]) != 1 || fabclient.NumInt(lp["placed"]) != 2 || fabclient.NumInt(lp["oldest_wait_s"]) != 90 {
				t.Fatalf("unexpected land_placement: %#v", lpRaw)
			}
			ef, ok := efRaw.(map[string]any)
			if !ok || fabclient.NumInt(ef["window_s"]) != 3600 || fabclient.NumInt(ef["ended"]) != 10 || fabclient.NumInt(ef["infra_failed"]) != 1 || fabclient.NumInt(ef["test_failed"]) != 1 {
				t.Fatalf("unexpected ended_failures: %#v", efRaw)
			}
		})
	}
}
