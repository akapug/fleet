package main

import (
	"encoding/json"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestResourceMeterUsesServerProjectionAndCheckIsNotVacuous(t *testing.T) {
	for _, arm := range []struct {
		state string
		code  int
	}{{"RED", 2}, {"UNKNOWN", 3}, {"OK", 0}} {
		for _, format := range []string{"--meter", "--json"} {
			t.Run(arm.state+format, func(t *testing.T) {
				setupEnv(t, func(op string, fields map[string]any) map[string]any {
					if op != "capacity.read" {
						t.Fatalf("unexpected op %s", op)
					}
					return map[string]any{"ok": true, "now": 1, "scope": "granted", "nodes": []any{}, "queued": []any{},
						"meter": map[string]any{"state": arm.state, "lines": []any{"RESOURCE METER " + arm.state}}}
				})
				code, out, stderr := captureLogCommand(t, "capacity", format, "--check")
				if code != arm.code {
					t.Fatalf("exit=%d want=%d out=%s stderr=%s", code, arm.code, out, stderr)
				}
				if format == "--meter" && !strings.Contains(out, "RESOURCE METER "+arm.state) {
					t.Fatalf("lost meter %s", out)
				}
				if format == "--json" {
					var decoded map[string]any
					if json.Unmarshal([]byte(out), &decoded) != nil {
						t.Fatalf("bad json %s", out)
					}
					meter, ok := decoded["meter"].(map[string]any)
					if !ok || meter["state"] != arm.state {
						t.Fatalf("lost state %v", decoded)
					}
				}
			})
		}
	}
}

func TestOldServerMeterIsUnknownNotGreen(t *testing.T) {
	if fabd.MeterExit(nil, true) != 3 || fabd.MeterExit(nil, false) != 0 {
		t.Fatal("missing measurements became green or broke old reads")
	}
	setupEnv(t, func(_ string, _ map[string]any) map[string]any {
		return map[string]any{"ok": true, "nodes": []any{}, "queued": []any{}}
	})
	code, out, _ := captureLogCommand(t, "capacity", "--meter", "--check")
	if code != 3 || !strings.Contains(out, "UNKNOWN") {
		t.Fatalf("exit=%d out=%s", code, out)
	}
}
