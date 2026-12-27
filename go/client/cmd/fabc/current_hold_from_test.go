package main

import "testing"

func TestHoldWritesNameTheirSeat(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "sess-1")
	named := func(fields map[string]any) bool {
		by, _ := fields["from"].(map[string]any)
		return by["seat"] == "seat-a" && by["session"] == "sess-1"
	}
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		switch op {
		case "admin.node.hold":
			return map[string]any{"ok": true, "until": 7300}
		case "node.drain":
			return map[string]any{"ok": true, "node": fields["node"], "gen": "d1-aa", "running": []any{},
				"hold":     map[string]any{"holder": "root", "gen": "d1-aa", "kind": "maintain", "reason": "ram"},
				"settings": map[string]any{"node.drain_wait_s": 60, "node.drain_poll_s": 1, "node.return_probe": []any{"probe", "{node}"},
					"node.return_canary_command": []any{"bash", "-c", "true"}, "node.return_canary_cores": 1, "node.return_canary_wait_s": 60}}
		case "job.submit":
			return map[string]any{"ok": true, "job": "job_canary"}
		case "job.get":
			return map[string]any{"ok": true, "job": map[string]any{"terminal": true, "state": "SUCCEEDED", "exit_code": 0}}
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION", "detail": op}
	})
	if code := run([]string{"maint", "box-a", "2", "why"}); code != 0 {
		t.Fatalf("maint set exit %d", code)
	}
	if code := run([]string{"maint", "box-a", "clear"}); code != 0 {
		t.Fatalf("maint clear exit %d", code)
	}
	if code := run([]string{"node", "maintain", "box-a", "--reason", "ram"}); code != 0 {
		t.Fatalf("node maintain exit %d", code)
	}
	fakeProbe(t, 0)
	if code := run([]string{"node", "return", "box-a"}); code != 0 {
		t.Fatalf("node return exit %d", code)
	}
	var holds, drains int
	for _, one := range s.Seen() {
		switch {
		case one.Op == "admin.node.hold":
			holds++
			if !named(one.Fields) {
				t.Fatalf("admin.node.hold sent no from: %+v", one.Fields)
			}
		case one.Op == "node.drain" && one.Fields["action"] != "status":
			drains++
			if !named(one.Fields) {
				t.Fatalf("node.drain %v sent no from: %+v", one.Fields["action"], one.Fields)
			}
		case one.Op == "node.drain":
			if _, set := one.Fields["from"]; set {
				t.Fatalf("a status read carried from: %+v", one.Fields)
			}
		}
	}
	if holds != 2 || drains != 2 {
		t.Fatalf("seen %d hold writes and %d drain writes, want 2 and 2: %+v", holds, drains, s.Seen())
	}
}

// A client whose environment names no seat sends no `from`: fabd then knows only the login, as before.
func TestHoldWritesNameNoSeatWithoutEnv(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("CLAUDE_CODE_SESSION_ID", "")
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op == "admin.node.hold" {
			return map[string]any{"ok": true, "until": 7300}
		}
		return map[string]any{"ok": true}
	})
	if code := run([]string{"maint", "box-a", "2", "why"}); code != 0 {
		t.Fatalf("maint set exit %d", code)
	}
	for _, one := range s.Seen() {
		if one.Op == "admin.node.hold" {
			if _, set := one.Fields["from"]; set {
				t.Fatalf("a seatless client sent from: %+v", one.Fields)
			}
			return
		}
	}
	t.Fatal("no admin.node.hold was sent")
}
