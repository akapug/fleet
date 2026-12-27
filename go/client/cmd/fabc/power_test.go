package main

import "testing"

// Exercise run's real native registration against the existing synthetic socket.
// No power command or provider is executed by these tests.
func TestRunPowerNativeRegistration(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "node": fields["node"], "held": true, "state": "on"}
	})
	for _, mode := range []string{"sleep", "down", "up"} {
		if code := run([]string{mode, "fixture"}); code != 0 {
			t.Fatalf("%s exit = %d", mode, code)
		}
	}
	if code := run([]string{"down", "fixture", "--no-poweroff"}); code != 0 {
		t.Fatalf("down --no-poweroff exit = %d", code)
	}
	t.Setenv("FLEET_CHAT_NAME", "seat-one")
	if code := run([]string{"sleep", "fixture", "--id", "b1-aa"}); code != 0 {
		t.Fatalf("sleep --id exit = %d", code)
	}
	seen := s.Seen()
	if len(seen) == 5 {
		by, _ := seen[4].Fields["from"].(map[string]any)
		if by["seat"] != "seat-one" || seen[4].Fields["id"] != "b1-aa" {
			t.Fatalf("a sleep says which seat asks and inside which booking: %+v", seen[4])
		}
	}
	if len(seen) != 5 || seen[0].Op != "node.sleep" || seen[1].Op != "node.down" || seen[2].Op != "node.up" || seen[3].Fields["no_poweroff"] != true {
		t.Fatalf("seen = %+v", seen)
	}
}

func TestRunPowerUnknownFlagsDoNotReachServer(t *testing.T) {
	s := setupEnv(t, func(op string, fields map[string]any) map[string]any {
		t.Fatalf("invalid request reached server: %s", op)
		return nil
	})
	for _, argv := range [][]string{{"sleep"}, {"sleep", "fixture", "--no-poweroff"}, {"sleep", "fixture", "--id"}, {"down", "fixture", "--id", "b1-aa"}, {"down", "fixture", "--kill-after", "1"}, {"up", "fixture", "--wake"}} {
		if code := run(argv); code != 1 {
			t.Fatalf("%v exit = %d", argv, code)
		}
	}
	if len(s.Seen()) != 0 {
		t.Fatal("invalid power request crossed the client door")
	}
}
