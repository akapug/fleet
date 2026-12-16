package main

// A front that drops a connection mid-request is a TRANSPORT failure, not a
// refusal, and the front must say which it is and whether the verb was retried.
// task/12265: `fleet seat down SOME-SEAT` failed with
// `fleet front: fleet seat down: read: EOF` under hub load at 22:49Z and
// succeeded on retry — and nothing in that message could say whether the first
// try had applied the mark. The fixture here kills the front after it has read
// the request, and holds both arms: an idempotent read is retried once, and a
// write is never retried and says its outcome is unknown.

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// droppingFront accepts a connection, answers the hello, reads the request, and
// then closes without a reply: the shape fleetd's own `transport.abort()` makes
// when a handler deadline or an admission refusal ends a call (fleetd/server.py
// `_serve`'s transport-failure arm). It counts every connection it accepted, so a
// test can see whether the client retried.
func droppingFront(t *testing.T, root string) (sockPath string, accepted func() int, stop func()) {
	t.Helper()
	if err := os.MkdirAll(filepath.Join(root, "run"), 0o700); err != nil {
		t.Fatal(err)
	}
	// The front's state root is the socket's grandparent (sock.StateRoot), and the
	// miss counter lives there: root/run/fleetd.sock puts both in root.
	sockPath = filepath.Join(root, "run", "fleetd.sock")
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	var mu sync.Mutex
	count := 0
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			mu.Lock()
			count++
			mu.Unlock()
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				if proto.WriteFrame(c, map[string]any{
					"ok": true, "proto": proto.Version, "server": "dropping/0.1",
					"min_proto": 1, "max_proto": 1,
					"domain_id": "drop-domain", "challenge": "drop-challenge"}) != nil {
					return
				}
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				// Read it, then gone: exactly a front that aborted the transport
				// after taking the request.
			}(conn)
		}
	}()
	return sockPath, func() int {
		mu.Lock()
		defer mu.Unlock()
		return count
	}, func() {
		ln.Close()
		<-done
		os.Remove(sockPath)
	}
}

// dropTable is a release table routing one read and one write to the front, each
// domain classifying its verbs the way routes.json does.
func dropTable() map[string]any {
	table := testTable("new")
	table["routes"] = map[string]string{"fleet seat list": "new", "fleet seat down": "new"}
	table["domains"] = map[string]any{"seats": map[string]any{
		"prefix": "fleet seat", "subcommands": true, "writer": "new",
		"reads":      []string{"fleet seat list", "fleet seat where"},
		"written_by": []string{"fleet seat down", "fleet seat rest", "fleet seat up"},
	}}
	return table
}

// TestADroppedConnectionNamesTheTransportAndRetryFollowsIdempotence holds both
// arms of task/12265 against a front that dies mid-request: the message says the
// connection was dropped by the transport (never a bare `read: EOF`), an
// idempotent read is retried once (two connections), and a write is not retried
// (one connection) and says its outcome is unknown.
func TestADroppedConnectionNamesTheTransportAndRetryFollowsIdempotence(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, dropTable())
	fleet := filepath.Join(filepath.Dir(entry), "fleet")
	home, err := os.MkdirTemp("/tmp", "dh")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	_, accepted, stop := droppingFront(t, filepath.Join(home, "_global", "fleetd-front"))
	defer stop()
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}

	// (1) An idempotent read: retried once, so the front sees two connections,
	// and the message still names the transport.
	out, stderr, code := runEntry(t, home, fleet, key, "seat", "list", "--json")
	if code != 2 || out != "" {
		t.Fatalf("read arm: code %d out %q stderr %q", code, out, stderr)
	}
	if n := accepted(); n != 2 {
		t.Errorf("idempotent read made %d connections, want 2 (one attempt plus its retry): %q", n, stderr)
	}
	assertTransportNamed(t, stderr)
	if !strings.Contains(stderr, "retried once") {
		t.Errorf("read arm: message does not say it retried: %q", stderr)
	}
	if strings.Contains(stderr, "outcome is unknown") {
		t.Errorf("read arm: an idempotent retry must not say the outcome is unknown: %q", stderr)
	}

	// (2) A write: never retried, so one connection, and the message says the
	// outcome is unknown. This is the seat-down shape from the incident.
	before := accepted()
	out, stderr, code = runEntry(t, home, fleet, key, "seat", "down", "some-seat")
	if code != 2 || out != "" {
		t.Fatalf("write arm: code %d out %q stderr %q", code, out, stderr)
	}
	if n := accepted() - before; n != 1 {
		t.Errorf("a write made %d connections, want 1 (never retried): %q", n, stderr)
	}
	assertTransportNamed(t, stderr)
	if !strings.Contains(stderr, "NOT retried") || !strings.Contains(stderr, "outcome is unknown") {
		t.Errorf("write arm: a dropped write must say it was not retried and its outcome is unknown: %q", stderr)
	}
	if strings.Contains(stderr, "retried once") {
		t.Errorf("write arm: a write must never be retried: %q", stderr)
	}
}

// assertTransportNamed says the miss says what happened: a dropped connection,
// never a bare `read: EOF` an operator cannot tell from a refusal.
func assertTransportNamed(t *testing.T, stderr string) {
	t.Helper()
	if !strings.Contains(stderr, "dropped the connection") || !strings.Contains(stderr, "transport failure") {
		t.Errorf("the miss does not name the transport: %q", stderr)
	}
	if strings.Contains(stderr, "read: EOF") {
		t.Errorf("the miss still prints a bare read: EOF: %q", stderr)
	}
}
