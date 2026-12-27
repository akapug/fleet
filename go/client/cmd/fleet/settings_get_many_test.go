package main

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// fakeSettingsGetMany is the authenticated peer for `fleet settings get`: it answers the handshake, captures the
// request and replies with the `out` lines the server's settings.get_many renders (or a named refusal).
func fakeSettingsGetMany(t *testing.T, root string, data map[string]any, ok bool, reason string) (sockPath string, cap *capturedRequest, stop func()) {
	t.Helper()
	sockPath = filepath.Join(root, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	cap = &capturedRequest{}
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				if proto.WriteFrame(c, map[string]any{
					"ok": true, "proto": proto.Version, "server": "fake/0.1", "min_proto": 1, "max_proto": 1,
					"domain_id": "fake-domain", "challenge": "fake-challenge"}) != nil {
					return
				}
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				cap.set(nil, req)
				if !ok {
					_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": reason})
					return
				}
				_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": data})
			}(conn)
		}
	}()
	return sockPath, cap, func() {
		ln.Close()
		<-done
		os.Remove(sockPath)
	}
}

func TestSettingsGetManyAnswersEachKeyInOneRequest(t *testing.T) {
	state := t.TempDir()
	seatKey(t, state)
	lines := []string{"console.chat_rooms_shown = 30 (default)", "fleet.culture = 'plain' (default)"}
	sockPath, cap, stop := fakeSettingsGetMany(t, state, map[string]any{"out": lines}, true, "")
	defer stop()
	out, errOut, rc := runCLI(t, "", "settings", "get", "console.chat_rooms_shown", "fleet.culture", "--sock", sockPath)
	if rc != 0 || errOut != "" {
		t.Fatalf("two known keys: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if out != lines[0]+"\n"+lines[1]+"\n" {
		t.Fatalf("the two lines did not arrive as answered: %q", out)
	}
	_, req := cap.snapshot()
	if req["op"] != "settings.get_many" {
		t.Fatalf("a multi-key ask did not ride settings.get_many: %v", req)
	}
	keys, ok := req["keys"].([]any)
	if !ok || len(keys) != 2 || keys[0] != "console.chat_rooms_shown" || keys[1] != "fleet.culture" {
		t.Fatalf("the keys did not arrive in order: %v", req["keys"])
	}

	// An unknown key: the server names it, and the call exits non-zero.
	sockPath2, _, stop2 := fakeSettingsGetMany(t, t.TempDir(), nil, false, "no.such_key is not a fleet settings key")
	defer stop2()
	out2, errOut2, rc2 := runCLI(t, "", "settings", "get", "console.chat_rooms_shown", "no.such_key", "--sock", sockPath2)
	if rc2 == 0 {
		t.Fatalf("an unknown key must exit non-zero: rc=%d stdout=%q stderr=%q", rc2, out2, errOut2)
	}
	if !strings.Contains(errOut2, "no.such_key") {
		t.Fatalf("the refusal must name the unknown key: %q", errOut2)
	}
}
