package main

import "testing"

// `fab maint reboot` reaches fabd's node.reboot op with each verb's fields, and a malformed ask never leaves the client.
func TestMaintRebootVerbs(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "node.holds" {
			return map[string]any{"ok": true, "holds": []any{}, "displaced": []any{}, "read_at": 1}
		}
		return map[string]any{"ok": true, "nodes": []any{map[string]any{"node": "fixture", "line": "reboot auto: current (kernel 1)"}}}
	})
	for _, argv := range [][]string{{"maint"}, {"maint", "reboot"}, {"maint", "reboot", "fixture", "--when-idle", "--reason", "xe lockup"},
		{"maint", "reboot", "fixture", "cancel"}} {
		if code := run(argv); code != 0 {
			t.Fatalf("%v exit = %d", argv, code)
		}
	}
	seen := s.Seen()
	if len(seen) != 5 || seen[0].Op != "node.holds" || seen[1].Fields["action"] != "status" || seen[2].Fields["action"] != "status" ||
		seen[3].Fields["action"] != "request" || seen[3].Fields["node"] != "fixture" || seen[3].Fields["reason"] != "xe lockup" ||
		seen[4].Fields["action"] != "cancel" {
		t.Fatalf("seen = %+v", seen)
	}
}

func TestMaintRebootRefusesWithoutWhenIdle(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		t.Fatalf("invalid request reached server: %s", op)
		return nil
	})
	for _, argv := range [][]string{{"maint", "reboot", "fixture"}, {"maint", "reboot", "a", "b"}} {
		if code := run(argv); code == 0 {
			t.Fatalf("%v exit = 0", argv)
		}
	}
	if len(s.Seen()) != 0 {
		t.Fatal("a malformed reboot ask crossed the client door")
	}
}
