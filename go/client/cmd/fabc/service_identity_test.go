package main

import (
	"encoding/json"
	"strings"
	"testing"
)

// fabd can stay on a release that live left: capacity says both, once, and a fabd on live adds no line.
func TestCapacityNamesTheLiveReleaseFabdDoesNotRun(t *testing.T) {
	const note = "fabd runs aaaaaaaaaaaa, live is bbbbbbbbbbbb: a reason"
	for _, identity := range []map[string]any{{"release_commit": "a", "live_note": note}, {"release_commit": "a"}} {
		setupEnv(t, func(string, map[string]any) map[string]any {
			return map[string]any{"ok": true, "nodes": []any{}, "queued": []any{}, "fabd": identity}
		})
		code, out, stderr := captureLogCommand(t, "capacity")
		want := 0
		if identity["live_note"] != nil {
			want = 1
		}
		if code != 0 || strings.Count(out, note+"\n") != want || strings.Count(out, "live is") != want {
			t.Fatalf("exit=%d out=%s stderr=%s", code, out, stderr)
		}
	}
}

func TestCapacityReportsServingIdentityAndOldServerUnknown(t *testing.T) {
	for _, known := range []bool{false, true} {
		for _, flag := range []string{"", "--meter", "--json"} {
			t.Run(flag+map[bool]string{false: "-old", true: "-known"}[known], func(t *testing.T) {
				identity := map[string]any{"release_commit": strings.Repeat("a", 40), "policy_digest": "sha256:" + strings.Repeat("b", 64)}
				setupEnv(t, func(op string, _ map[string]any) map[string]any {
					if op != "capacity.read" {
						t.Fatalf("unexpected op %s", op)
					}
					reply := map[string]any{"ok": true, "nodes": []any{}, "queued": []any{}}
					if known {
						reply["fabd"] = identity
					}
					return reply
				})
				args := []string{"capacity"}
				if flag != "" {
					args = append(args, flag)
				}
				code, out, stderr := captureLogCommand(t, args...)
				if code != 0 {
					t.Fatalf("exit=%d out=%s stderr=%s", code, out, stderr)
				}
				if flag == "--json" {
					var doc map[string]any
					if err := json.Unmarshal([]byte(out), &doc); err != nil {
						t.Fatal(err, out)
					}
					if known {
						got, _ := doc["fabd"].(map[string]any)
						if got["release_commit"] != identity["release_commit"] || got["policy_digest"] != identity["policy_digest"] {
							t.Fatal(doc)
						}
					} else if doc["fabd"] != nil {
						t.Fatal(doc)
					}
				} else {
					want := "fabd release UNKNOWN policy UNKNOWN"
					if known {
						want = "fabd release " + identity["release_commit"].(string) + " policy " + identity["policy_digest"].(string)
					}
					if !strings.Contains(out, want) {
						t.Fatal(out)
					}
				}
			})
		}
	}
}
