package main

import (
	"strings"
	"testing"
)

func TestMaintExpiry(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "node.reboot" {
			return map[string]any{"ok": true, "nodes": []any{}}
		}
		return map[string]any{"ok": true, "read_at": 1796800000, "holds": []any{
			map[string]any{"node": "drain", "until": nil, "reason": "repair"},
			map[string]any{"node": "marker", "until": 253_402_300_799},
			map[string]any{"node": "missing"},
			map[string]any{"node": "bad", "until": "oops"},
			map[string]any{"node": "finite", "until": 1796808100},
		}}
	})
	code, out, err := captureLogCommand(t, "maint")
	want := `MAINT drain      expires in indefinite  reason: repair
MAINT marker     expires in indefinite  reason: (none)
MAINT missing    expires in unknown  reason: (none)
MAINT bad        expires in unknown  reason: (none)
MAINT finite     expires in 2h15m  reason: (none)`
	if code != 0 || strings.TrimSpace(out) != want {
		t.Fatalf("maint exit %d, stderr %q, got:\n%s\nwant:\n%s", code, err, out, want)
	}
}
