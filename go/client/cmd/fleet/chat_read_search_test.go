package main


import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/testdir"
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

func TestChatSearchMeaning(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	path, requests := attemptFront(t, []map[string]any{{"ok": true, "data": map[string]any{"lines": []string{}, "rc": 0}}})
	out := serveChatSearch([]string{"--meaning", "--room", "line:room", "fresh", "fruit"}, routeCall{socket: path, timeout: time.Second})
	if !out.served || out.exit != 0 {
		t.Fatalf("not served: %+v", out)
	}
	if req := <-requests; req["meaning"] != true || req["room"] != "line:room" || req["pattern"] != "fresh fruit" {
		t.Error("wrong meaning fields")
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
		{[]string{"--room", "ops", "--", "--meaning"}, "--meaning", true},
		{[]string{"amber", "blue"}, "amber blue", false},
	} {
		path, requests := attemptFront(t, []map[string]any{{"ok": true, "data": map[string]any{"lines": []string{"one", "two"}, "rc": 0}}})
		out := serveChatSearch(tc.args, routeCall{socket: path, timeout: time.Second})
		if !out.served || out.exit != 0 {
			t.Errorf("%v: not served: %+v", tc.args, out)
			continue
		}
		req := <-requests
		if req["meaning"] != nil || req["op"] != "chat.search" || req["pattern"] != tc.pattern || (req["literal"] == true) != tc.literal ||
			(tc.pattern == nil && req["seat"] != "alice" && req["room"] != "ops") {
			t.Errorf("%v: wrong search fields", tc.args)
		}
	}
}

// A joined search can still be rechecking access when the ordinary read budget expires.
func TestChatSearchJoinedPatience(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	table, err := loadRoutes(testdir.Dir(t))
	if err != nil {
		t.Fatal(err)
	}
	service, ok := table.serviceFor("fleet")
	if !ok {
		t.Fatal("no fleet service")
	}
	const verb = "fleet chat search"
	dir, err := os.MkdirTemp("", "cs")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	path := filepath.Join(dir, "front.sock")
	done := make(chan struct{})
	defer close(done)
	_, stop := mockFront(t, path, "search", func(conn net.Conn) {
		var req map[string]any
		if proto.ReadFrame(conn, &req) != nil {
			return
		}
		select {
		case <-time.After(2200 * time.Millisecond):
		case <-done:
			return
		}
		_ = proto.WriteFrame(conn, map[string]any{"ok": true, "data": map[string]any{"lines": []string{}, "rc": 0}})
	})
	defer stop()
	for _, args := range [][]string{{"--room=line:room", "fruit"}, {"--meaning", "fruit", "--room", "line:room"}} {
		call := routeCall{socket: path, timeout: service.timeoutFor(verb, args), verb: verb}
		if out := routeHandlers[verb](args, call); !out.served || out.exit != 0 {
			t.Errorf("%v: joined answer lost (route %s): %v", args, call.timeout, out.miss)
		}
	}
	for _, args := range [][]string{
		{"fruit"}, {"--room", "local", "line:room"}, {"--room=:room", "fruit"}, {"--room=line:", "fruit"},
		{"--room=line:room"}, {"--room=line:room", ""}, {"--room=line:room", "--seat=a", "fruit"},
		{"--room=line:room", "--count=seat", "fruit"}, {"--room=line:room", "--", "fruit"},
	} {
		out := serveChatSearch(args, routeCall{socket: path, timeout: 100 * time.Millisecond})
		if !deadlineMiss(out.miss) {
			t.Errorf("%v: ordinary budget lost: %+v", args, out)
		}
	}
}
