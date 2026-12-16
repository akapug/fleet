package main

import (
	"strings"
	"testing"
)

// A seat calls `fleet chat read --caught-up [--room R]` from a runtime that names its session in the environment, so the read's
// fields always carry it. 11-11: every such call refused "--caught-up takes only --room, not --session".
func TestCaughtUpCarriesTheRuntimeSessionAndRefusesATypedFlag(t *testing.T) {
	for _, name := range []string{"CLAUDE_SESSION_ID", "CODEX_SESSION_ID", "MUSE_SESSION_ID"} {
		t.Setenv(name, "")
	}
	t.Setenv("CLAUDE_CODE_SESSION_ID", "5e55107d-0000-4000-8000-000000000001")
	t.Setenv("FLEET_CHAT_ROOM", "")
	for _, args := range [][]string{{"--caught-up"}, {"--caught-up", "--room", "room-b"}, {"--room=room-b", "--caught-up"}} {
		fields, _, _, _, _, errMsg := parseChatReadArgs(args)
		if errMsg != "" {
			t.Fatalf("%v: %s", args, errMsg)
		}
		up, refusal := caughtUpRequest(fields)
		if refusal != "" {
			t.Fatalf("%v refused: %s", args, refusal)
		}
		if up["session"] != "5e55107d-0000-4000-8000-000000000001" {
			t.Fatalf("%v: the runtime's session does not ride along: %v", args, up)
		}
		if len(args) > 1 && up["room"] != "room-b" {
			t.Fatalf("%v: --room lost: %v", args, up)
		}
		if _, ok := up["caught_up"]; ok {
			t.Fatalf("%v: the flag itself is no field of chat.caught_up: %v", args, up)
		}
	}
	fields, _, _, _, _, errMsg := parseChatReadArgs([]string{"--caught-up", "--last", "3"})
	if errMsg != "" {
		t.Fatal(errMsg)
	}
	if _, refusal := caughtUpRequest(fields); !strings.Contains(refusal, "not --last") {
		t.Fatalf("a typed flag beside --caught-up still refuses by name, got %q", refusal)
	}
}
