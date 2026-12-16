package main

import (
	"encoding/hex"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// postFront is a fake fleetd that answers each op from `answers` (the same answer every time that op is asked) until the test
// ends. It stands for a front's replies only; what a real front returns is not changed here.
func postFront(t *testing.T, answers map[string]map[string]any) string {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "ns")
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
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				conn.SetDeadline(time.Now().Add(5 * time.Second))
				var hello, request map[string]any
				if proto.ReadFrame(conn, &hello) != nil ||
					proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version, "min_proto": proto.Version,
						"max_proto": proto.Version, "domain_id": "synthetic", "challenge": "synthetic"}) != nil ||
					proto.ReadFrame(conn, &request) != nil {
					return
				}
				op, _ := request["op"].(string)
				answer, ok := answers[op]
				if !ok {
					answer = map[string]any{"ok": false, "error": "unknown_op"}
				}
				proto.WriteFrame(conn, answer)
			}(conn)
		}
	}()
	return path
}

var preparedRow = map[string]any{"ok": true, "data": map[string]any{
	"row":      map[string]any{"id": "abcdef012345", "from": "seat-a", "text": "hello"},
	"room":     "main",
	"typed":    false,
	"to":       nil,
	"sign_hex": hex.EncodeToString([]byte("arc-chat-row/1\n{}")),
	"notes":    []string{},
	"rc":       0,
}}

func postCLI(t *testing.T, sock string) (stdout, stderr string, rc int) {
	t.Helper()
	return runCLI(t, "", "chat", "post", "--sock", sock, "--key-file", writeSeatKey(t), "hello")
}

func lastLine(text string) string {
	lines := strings.Split(strings.TrimRight(text, "\n"), "\n")
	return lines[len(lines)-1]
}

// 11-25 01:21Z: a `fleet chat post` waited 34 s on a busy session fence, the front answered session_busy and stored nothing,
// and the caller's script read it as success. Every reply that stores nothing ends the command non-zero, its last line
// starting NOT STORED with the front's reason, whichever step refused it.
func TestAPostTheFrontDidNotStoreSaysNotStoredLastAndExitsNonZero(t *testing.T) {
	busy := map[string]any{"ok": false, "error": "session_busy", "detail": "session fence is busy; no consumer effects started"}
	refused := map[string]any{"ok": true, "data": map[string]any{"lines": []string{}, "notes": []string{"fleet chat: --dm wants a seat name"}, "rc": 2}}
	for _, tc := range []struct {
		name    string
		answers map[string]map[string]any
		reason  string
	}{
		{"commit session_busy", map[string]map[string]any{"chat.post_prepare": preparedRow, "chat.post": busy}, "session_busy: session fence is busy"},
		{"prepare session_busy", map[string]map[string]any{"chat.post_prepare": busy}, "session_busy: session fence is busy"},
		{"commit saturated", map[string]map[string]any{"chat.post_prepare": preparedRow,
			"chat.post": {"ok": false, "error": "work_saturated", "detail": "busy: fast lane queue"}}, "work_saturated: busy"},
		{"commit refused", map[string]map[string]any{"chat.post_prepare": preparedRow, "chat.post": refused}, "fleet chat: --dm wants a seat name"},
		{"prepare refused", map[string]map[string]any{"chat.post_prepare": refused}, "fleet chat: --dm wants a seat name"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			stdout, stderr, rc := postCLI(t, postFront(t, tc.answers))
			if rc == 0 {
				t.Fatalf("exit 0 for a post the front did not store\nstdout %q\nstderr %q", stdout, stderr)
			}
			last := lastLine(stderr)
			if !strings.HasPrefix(last, "NOT STORED: "+tc.reason) {
				t.Fatalf("last line %q, want it to start %q\nstdout %q\nstderr %q", last, "NOT STORED: "+tc.reason, stdout, stderr)
			}
		})
	}
}

// A stored post is unchanged: exit 0, its id line on stdout, and no NOT STORED anywhere. A stored row nobody can read (RECIPIENT
// DOWN, rc 1) stays what it was too: non-zero, but stored, so it never says NOT STORED.
func TestAStoredPostExitsZeroWithItsIdLineUnchanged(t *testing.T) {
	stored := map[string]any{"ok": true, "data": map[string]any{"lines": []string{"posted abcdef012345 to main"}, "notes": []string{},
		"rc": 0, "room": "main", "wrote": true}}
	stdout, stderr, rc := postCLI(t, postFront(t, map[string]map[string]any{"chat.post_prepare": preparedRow, "chat.post": stored}))
	if rc != 0 || stdout != "posted abcdef012345 to main\n" || strings.Contains(stdout+stderr, "NOT STORED") {
		t.Fatalf("rc %d stdout %q stderr %q: want exit 0 and the id line alone", rc, stdout, stderr)
	}
	down := map[string]any{"ok": true, "data": map[string]any{"lines": []string{"posted abcdef012345 to main"},
		"notes": []string{"RECIPIENT DOWN: seat-b"}, "rc": 1, "room": "main", "wrote": true}}
	stdout, stderr, rc = postCLI(t, postFront(t, map[string]map[string]any{"chat.post_prepare": preparedRow, "chat.post": down}))
	if rc != 1 || strings.Contains(stdout+stderr, "NOT STORED") {
		t.Fatalf("rc %d stdout %q stderr %q: a stored row to a down seat exits 1 and is not NOT STORED", rc, stdout, stderr)
	}
}
