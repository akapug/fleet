package main

import (
	"net"
	"os"
	"path/filepath"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// attemptFront is a fake fleetd: `answers[i]` is what its i-th connection says, nil being no answer at all (the try times out);
// every request it reads is sent on the channel.
func attemptFront(t *testing.T, answers []map[string]any) (string, chan map[string]any) {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "at")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "front.sock")
	listener, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { listener.Close() })
	requests := make(chan map[string]any, len(answers))
	go func() {
		for _, answer := range answers {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			conn.SetDeadline(time.Now().Add(5 * time.Second))
			var hello, request map[string]any
			if proto.ReadFrame(conn, &hello) == nil &&
				proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version, "min_proto": proto.Version,
					"max_proto": proto.Version, "domain_id": "synthetic", "challenge": "synthetic"}) == nil &&
				proto.ReadFrame(conn, &request) == nil {
				requests <- request
				if answer != nil {
					proto.WriteFrame(conn, answer)
				} else {
					var drain map[string]any
					proto.ReadFrame(conn, &drain) // holds the try open until the client gives up on it
				}
			}
			conn.Close()
		}
	}()
	return path, requests
}

// Every try of one write carries the one attempt id fleetd joins on (task/12265 follow-on): a try the client gave up on is
// still running there, and a retry with another id, or none, started the same work again.
func TestEveryTryOfOneWriteCarriesOneAttempt(t *testing.T) {
	ok := map[string]any{"ok": true, "data": map[string]any{}}
	path, requests := attemptFront(t, []map[string]any{nil, nil, ok, ok})
	key := writeSeatKey(t)
	fields := map[string]any{"via": "meld", "args": []string{"say", "r", "x"}}
	if _, err := chatRetry(path, key, 200*time.Millisecond, 5*time.Second, proto.Request{Op: "chat.meld", Fields: fields}); err != nil {
		t.Fatal(err)
	}
	var seen []any
	for i := 0; i < 3; i++ {
		seen = append(seen, (<-requests)["attempt"])
	}
	id, _ := seen[0].(string)
	if len(id) < 16 || seen[1] != id || seen[2] != id {
		t.Fatalf("the tries of one write carried attempts %v, want one id on all three", seen)
	}
	if _, err := chatRetry(path, key, 200*time.Millisecond, 5*time.Second, proto.Request{Op: "chat.meld", Fields: fields}); err != nil {
		t.Fatal(err)
	}
	if next := (<-requests)["attempt"]; next == id || next == nil {
		t.Fatalf("a second write reused the first one's attempt %v", next)
	}
}

// A fleetd from before attempts refuses the field it doesn't know; the write is then sent once more without it, as before.
func TestAnOlderFleetdThatRefusesTheAttemptGetsTheWriteWithoutIt(t *testing.T) {
	path, requests := attemptFront(t, []map[string]any{{"ok": false, "error": "unsupported_field"}, {"ok": true, "data": map[string]any{}}})
	key := writeSeatKey(t)
	resp, err := chatRetry(path, key, time.Second, 5*time.Second, proto.Request{Op: "chat.post", Fields: map[string]any{"id": "x"}})
	if err != nil || !resp.OK {
		t.Fatalf("resp %+v err %v", resp, err)
	}
	if first, second := <-requests, <-requests; first["attempt"] == nil || second["attempt"] != nil {
		t.Fatalf("first %v second %v: want the attempt, then the write without it", first["attempt"], second["attempt"])
	}
}
