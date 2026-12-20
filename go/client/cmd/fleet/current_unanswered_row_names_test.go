package main


import (
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// serveHookAnswer serves one canned answer to every hook call on path (nil: take the call and never answer inside the
// caller's patience); the returned func stops it.
func serveHookAnswer(t *testing.T, path string, answer *proto.Response) func() {
	t.Helper()
	ln, err := net.Listen("unix", path)
	if err != nil {
		t.Fatalf("listen %s: %v", path, err)
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				var h map[string]any
				if proto.ReadFrame(conn, &h) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "mock", DomainID: "test", Challenge: "00112233"})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				if answer == nil {
					time.Sleep(10 * time.Second) // a front that never answers inside the caller's patience
					return
				}
				_ = proto.WriteFrame(conn, *answer)
			}(c)
		}
	}()
	return func() { ln.Close(); <-done }
}

func TestAnUnansweredRowNamesTheFrontAndTheCheckItWaitedOn(t *testing.T) {
	gate := `{"hook_event_name":"PreToolUse","session_id":"s1","tool_name":"Bash","tool_use_id":"toolu_1","tool_input":{"command":"ls"}}`
	late := &proto.Response{OK: false, Error: "hook_deadline", Detail: "PreToolUse past 7s"}
	for _, tc := range []struct {
		name           string
		native         *proto.Response
		by, handedBack string
	}{
		{"handed back", &proto.Response{OK: false, Error: "hook_unavailable", Detail: "not_moved:door.store_cold"}, "python", "door.store_cold"},
		{"native", late, "native", ""},
	} {
		state, err := os.MkdirTemp("", "nr-")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.RemoveAll(state) })
		primarySock := filepath.Join(state, "run", "fleetd.sock")
		if err := os.MkdirAll(filepath.Dir(primarySock), 0o700); err != nil {
			t.Fatal(err)
		}
		stopPrimary := serveHookAnswer(t, primarySock, late)
		stopNative := serveHookAnswer(t, filepath.Join(state, "run", "fleetd-native.sock"), tc.native)
		setRouteWords(t, primarySock, "ops", "hook")
		setRouteWords(t, primarySock, "events", "PreToolUse")
		_, errOut, rc := runCLI(t, gate, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "500")
		stopNative()
		stopPrimary()
		rows := counterRows(t, state)
		if rc != 0 || len(rows) != 1 || rows[0]["why"] != "hook_deadline" || rows[0]["answered_by"] != tc.by {
			t.Fatalf("%s: rc=%d stderr=%q rows=%v; want one hook_deadline row answered_by %s", tc.name, rc, errOut, rows, tc.by)
		}
		if got, _ := rows[0]["handback_reason"].(string); got != tc.handedBack {
			t.Fatalf("%s: handback_reason %q, want %q: %v", tc.name, got, tc.handedBack, rows[0])
		}
	}
}
