package main


import (
	"net"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// keylessFront is a fake fleetd: it accepts, handshakes, and records every request it reads. dialled is how many
// connections reached it at all.
func keylessFront(t *testing.T) (sockPath string, dialled *atomic.Int32, seen chan map[string]any) {
	t.Helper()
	dir, err := os.MkdirTemp("", "ksr-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	sockPath = filepath.Join(dir, "fleetd.sock")
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	dialled = &atomic.Int32{}
	seen = make(chan map[string]any, 8)
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			dialled.Add(1)
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				if proto.WriteFrame(c, map[string]any{
					"ok": true, "proto": proto.Version, "server": "fake/0.1",
					"min_proto": 1, "max_proto": 1,
					"domain_id": "fake-domain", "challenge": "fake-challenge"}) != nil {
					return
				}
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				seen <- req
				_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{"echo": true}})
			}(conn)
		}
	}()
	return sockPath, dialled, seen
}

// TestKeylessSettingsReadDialsAndWriteIsRefused: the loosened check. A keyless settings.cli_read dials; a keyless
// settings.cli_write is refused before any dial, as today.
func TestKeylessSettingsReadDialsAndWriteIsRefused(t *testing.T) {
	sockPath, dialled, seen := keylessFront(t)
	t.Setenv("FLEETD_KEY_FILE", "")

	resp, err := callOp(sockPath, "", 2*time.Second, proto.Request{Op: "settings.cli_read",
		Fields: map[string]any{"product": "fleet", "argv": []string{"get", "accounts.fleet_home_path"}}})
	if err != nil {
		t.Fatalf("a keyless settings.cli_read was refused before any dial: %v", err)
	}
	if !resp.OK {
		t.Fatalf("a keyless settings.cli_read was not answered: %+v", resp)
	}
	if dialled.Load() != 1 {
		t.Fatalf("a keyless settings.cli_read dialled %d times, want 1", dialled.Load())
	}
	select {
	case req := <-seen:
		if op, _ := req["op"].(string); op != "settings.cli_read" {
			t.Fatalf("the front read op %q, want settings.cli_read", op)
		}
	default:
		t.Fatal("the front read no request")
	}

	dialled.Store(0)
	_, err = callOp(sockPath, "", 2*time.Second, proto.Request{Op: "settings.cli_write",
		Fields: map[string]any{"product": "fleet", "argv": []string{"set", "k", "v"}}})
	if err == nil {
		t.Fatal("a keyless settings.cli_write dialled; it must be refused before any dial")
	}
	if dialled.Load() != 0 {
		t.Fatalf("a keyless settings.cli_write dialled %d times, want 0", dialled.Load())
	}
}
