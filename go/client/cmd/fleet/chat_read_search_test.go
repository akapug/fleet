package main


import (
	"strings"
	"testing"
	"time"
)

func TestChatReadUnknownSearchFlagNamesTheSearchVerb(t *testing.T) {
	for _, tc := range []struct {
		flag string
		args []string
	}{
		{"--grep", []string{"--room", "r", "--grep", "needle"}},
		{"--grep", []string{"--room", "r", "--grep=needle"}},
		{"--search", []string{"--room", "r", "--search", "needle"}},
		{"--find", []string{"--room", "r", "--find", "needle"}},
	} {
		_, _, _, _, _, errMsg := parseChatReadArgs(tc.args)
		if errMsg == "" {
			t.Fatalf("%v: want a refusal, got none", tc.args)
		}
		if !strings.Contains(errMsg, "unknown flag "+tc.flag) {
			t.Errorf("%v: the refusal still names the flag: %q", tc.args, errMsg)
		}
		if !strings.Contains(errMsg, "fleet chat search PATTERN --room ROOM") {
			t.Errorf("%v: the refusal names the existing search verb: %q", tc.args, errMsg)
		}
	}
	// Another unknown flag is not a search: it keeps the plain answer.
	_, _, _, _, _, errMsg := parseChatReadArgs([]string{"--room", "r", "--zz-made-up"})
	if errMsg == "" || strings.Contains(errMsg, "fleet chat search") {
		t.Fatalf("a non-search unknown flag keeps the plain refusal: %q", errMsg)
	}
}

func TestChatSearchScopedPattern(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	for _, args := range [][]string{{"--room", "--full"}, {"--seat="}, {"--room", "ops", "--"}} {
		if out := serveChatSearch(args, routeCall{socket: "absent"}); out.served || out.miss != nil {
			t.Errorf("%v: incomplete flag reached search", args)
		}
	}
	for _, tc := range []struct {
		args    []string
		pattern any
		literal bool
	}{
		{[]string{"--seat", "alice", "--limit", "1"}, nil, false},
		{[]string{"--room=ops"}, nil, false},
		{[]string{"--room=ops", ""}, "", false},
		{[]string{".", "--room", "ops"}, ".", false},
		{[]string{"--room", "ops", "--", "."}, ".", true},
		{[]string{"amber", "blue"}, "amber blue", false},
	} {
		path, requests := attemptFront(t, []map[string]any{{"ok": true, "data": map[string]any{"lines": []string{"one", "two"}, "rc": 0}}})
		out := serveChatSearch(tc.args, routeCall{socket: path, timeout: time.Second})
		if !out.served || out.exit != 0 {
			t.Errorf("%v: not served: %+v", tc.args, out)
			continue
		}
		req := <-requests
		if req["op"] != "chat.search" || req["pattern"] != tc.pattern || (req["literal"] == true) != tc.literal ||
			(tc.pattern == nil && req["seat"] != "alice" && req["room"] != "ops") {
			t.Errorf("%v: wrong search fields", tc.args)
		}
	}
}
