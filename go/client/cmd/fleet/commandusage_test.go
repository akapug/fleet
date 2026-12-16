package main

import (
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestNativePublicCommandHelpIsLocal(t *testing.T) {
	client := buildClient(t)
	table := movedTable()
	routes := table["routes"].(map[string]string)
	for _, verb := range []string{"fleet chat dm", "fleet chat pending", "fleet chat reply", "fleet chat redact"} {
		routes[verb] = "new"
	}
	_, entry := plantPair(t, client, table)
	for _, args := range [][]string{
		{"chat", "post", "--help"}, {"chat", "dm", "--help"},
		{"chat", "pending", "--help"}, {"chat", "read", "--help"},
		{"chat", "reply", "--help"}, {"chat", "redact", "--help"}, {"chat", "--help"},
	} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if code != 0 || stderr != "" || !strings.Contains(out, "usage: fleet chat") || strings.Contains(out, "old ") {
			t.Fatalf("local help %q: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
	// Settings is not routed by this test's table. Its direct compiled handler
	// has local help; the product front must not claim an unregistered route.
	out, stderr, code := runEntry(t, t.TempDir(), client, nil, "settings", "--help")
	if code != 0 || stderr != "" || !strings.Contains(out, "usage: fleet settings") {
		t.Fatalf("compiled settings help: code=%d out=%q err=%q", code, out, stderr)
	}
	if strings.Contains(out, " | diff") || strings.Contains(out, " | --all") ||
		!strings.Contains(out, "fleet settings revert KEY --because TEXT") ||
		!strings.Contains(out, "diff and revert --all are not served") {
		t.Fatalf("compiled settings help advertises unsupported operations: %q", out)
	}
	// The table routes settings nowhere new: a help ask says it is not yet, on stdout, exit 0.
	out, stderr, code = runEntry(t, t.TempDir(), entry, nil, "settings", "--help")
	if !answeredNotYet(out, stderr, code, "fleet settings") || ranTripwire(out, code) {
		t.Fatalf("settings help with no route: code=%d out=%q err=%q", code, out, stderr)
	}
	// Literal body flags are not help and still need the caller's key.
	out, stderr, code = runEntry(t, t.TempDir(), entry, nil, "chat", "post", "--", "--help")
	if code != 2 || strings.Contains(out, "usage:") || !strings.Contains(stderr, "no seat key") {
		t.Fatalf("literal body bypassed execution boundary: code=%d out=%q err=%q", code, out, stderr)
	}
}

func TestCompiledChatReadExplainsRoomSpellingWithoutChangingLane(t *testing.T) {
	client := buildClient(t)
	// Keep the Unix socket below sun_path's limit under Fab's isolated TMPDIR.
	dir, err := os.MkdirTemp("", "chat-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "chat.sock")
	listener, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	listener.(*net.UnixListener).SetDeadline(time.Now().Add(10 * time.Second))
	requests := make(chan map[string]any, 2)
	finished := make(chan error, 1)
	go func() {
		for i := 0; i < 2; i++ {
			conn, err := listener.Accept()
			if err != nil {
				finished <- err
				return
			}
			conn.SetDeadline(time.Now().Add(5 * time.Second))
			var hello, request map[string]any
			err = proto.ReadFrame(conn, &hello)
			if err == nil {
				err = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version, "min_proto": proto.Version, "max_proto": proto.Version, "domain_id": "synthetic", "challenge": "synthetic"})
			}
			if err == nil {
				err = proto.ReadFrame(conn, &request)
			}
			if err == nil {
				requests <- request
				if i == 0 {
					err = proto.WriteFrame(conn, map[string]any{"ok": false, "error": "not_your_lane"})
				} else {
					err = proto.WriteFrame(conn, map[string]any{"ok": true, "data": map[string]any{"lines": []string{"synthetic shared room"}, "notes": []string{}, "rc": 0}})
				}
			}
			conn.Close()
			if err != nil {
				finished <- err
				return
			}
		}
		finished <- nil
	}()
	key := writeSeatKey(t)
	out, stderr, code := runEntry(t, t.TempDir(), client, nil, "chat", "read", "rebuild", "--sock", path, "--key-file", key)
	if code != 2 || out != "" || !strings.Contains(stderr, "not_your_lane") || !strings.Contains(stderr, "--room ROOM") {
		t.Fatalf("positional denial: code=%d out=%q err=%q", code, out, stderr)
	}
	out, stderr, code = runEntry(t, t.TempDir(), client, nil, "chat", "read", "--room", "rebuild", "--sock", path, "--key-file", key)
	if code != 0 || stderr != "" || !strings.Contains(out, "synthetic shared room") {
		t.Fatalf("explicit room: code=%d out=%q err=%q", code, out, stderr)
	}
	if err := <-finished; err != nil {
		t.Fatal(err)
	}
	first, second := <-requests, <-requests
	if first["positional"] != "rebuild" || first["room"] != nil || second["room"] != "rebuild" || second["positional"] != nil {
		t.Fatal(fmt.Sprintf("lane identity was rewritten: first=%v second=%v", first["positional"], second["room"]))
	}
}

// A post with no seat key is refused at once: no restart of fleetd can give this process a key, so chatRetry does not
// ride out its 30 s patience first (11-12: `fleet chat post hello` with no key took 29 s to say "no seat key"). A dial
// that fails is still retried: a restarting fleetd is the patience's one job.
func TestChatRetryAnswersAMissingKeyAtOnceAndStillRidesOutADeadSocket(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", "")
	socket := filepath.Join(t.TempDir(), "absent.sock")
	began := time.Now()
	_, err := chatRetry(socket, "", time.Second, chatPatience, proto.Request{Op: "chat.post", Fields: map[string]any{}})
	if err == nil || !strings.Contains(err.Error(), "no seat key") || time.Since(began) > 2*time.Second {
		t.Fatalf("no key: err %v after %v", err, time.Since(began))
	}
	key := writeSeatKey(t)
	began = time.Now()
	_, err = chatRetry(socket, key, 100*time.Millisecond, 700*time.Millisecond, proto.Request{Op: "chat.post", Fields: map[string]any{}})
	if err == nil || time.Since(began) < 300*time.Millisecond {
		t.Fatalf("a dead socket was not retried: err %v after %v", err, time.Since(began))
	}
}
