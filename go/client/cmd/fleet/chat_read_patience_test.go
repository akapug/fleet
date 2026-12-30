package main


import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// readFront is a fake fleetd: connection i says answers[i]; a nil answer holds that connection open until the client
// gives up on it (a front handing over, its call still in flight).
type readFront struct {
	mu      sync.Mutex
	answers []map[string]any
	calls   int
}

func (f *readFront) serve(t *testing.T) string {
	t.Helper()
	dir, err := os.MkdirTemp("", "rp")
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
			go func(c net.Conn) {
				defer c.Close()
				c.SetDeadline(time.Now().Add(10 * time.Second))
				var hello, request map[string]any
				if proto.ReadFrame(c, &hello) != nil ||
					proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version, "min_proto": proto.Version,
						"max_proto": proto.Version, "domain_id": "synthetic", "challenge": "synthetic"}) != nil ||
					proto.ReadFrame(c, &request) != nil {
					return
				}
				f.mu.Lock()
				n := f.calls
				f.calls++
				var answer map[string]any
				if n < len(f.answers) {
					answer = f.answers[n]
				}
				f.mu.Unlock()
				if answer == nil {
					// Hold the connection open: the client's own deadline ends it, as a restarting front does.
					var drain map[string]any
					proto.ReadFrame(c, &drain)
					return
				}
				proto.WriteFrame(c, answer)
			}(conn)
		}
	}()
	return path
}

// A front that takes the first call and never answers, then answers: the read rides out the restart and prints one
// answer, never the timeout line. The patience is short so the test is fast.
func TestChatReadRidesOutARestartingFrontAndPrintsOneAnswer(t *testing.T) {
	t.Setenv("FLEET_CHAT_RETRY_PATIENCE_MS", "1500")
	t.Setenv("FLEET_CHAT_RETRY_BACKOFF_MS", "20")
	front := &readFront{answers: []map[string]any{
		nil, // the first connection takes the call and never answers: the front handing over
		{"ok": true, "data": map[string]any{"lines": []string{"the row that waited"}, "notes": []string{}, "rc": 0}},
	}}
	sock := front.serve(t)
	key := writeSeatKey(t)
	out, stderr, rc := runCLI(t, "", "chat", "read", "--room", "main", "--sock", sock, "--key-file", key, "--timeout", "300")
	if rc != 0 {
		t.Fatalf("rc=%d: want the answered read, stderr=%q", rc, stderr)
	}
	if !strings.Contains(out, "the row that waited") {
		t.Fatalf("stdout=%q: want the answered row printed whole", out)
	}
	if strings.Contains(stderr, "i/o timeout") || strings.Contains(stderr, "did not answer") {
		t.Fatalf("stderr=%q: a read that was answered must not print the no-answer line", stderr)
	}
}

// A front that never answers: the read ends with the new line and prints no answer (a half answer is thrown away).
func TestChatReadNeverAnsweredEndsWithTheNewLine(t *testing.T) {
	t.Setenv("FLEET_CHAT_RETRY_PATIENCE_MS", "400")
	t.Setenv("FLEET_CHAT_RETRY_BACKOFF_MS", "20")
	front := &readFront{answers: []map[string]any{nil, nil, nil, nil}}
	sock := front.serve(t)
	key := writeSeatKey(t)
	out, stderr, rc := runCLI(t, "", "chat", "read", "--room", "main", "--sock", sock, "--key-file", key, "--timeout", "300")
	if rc == 0 {
		t.Fatalf("rc=0 stdout=%q: a never-answered read must not succeed", out)
	}
	if out != "" {
		t.Fatalf("stdout=%q: a half answer must never be printed", out)
	}
	if !strings.Contains(stderr, "did not answer") || !strings.Contains(stderr, "Ask again") ||
		!strings.Contains(stderr, "fleet ping") {
		t.Fatalf("stderr=%q: want the new line naming the way on", stderr)
	}
}

// A read that never asked — no seat key, which callTarget answers as unretried at once — keeps the old "fleetc:" line,
// not the new "did not answer" one: the new line only makes sense when the call actually asked and rode out the patience.
func TestChatReadWithNoKeyKeepsTheOldLine(t *testing.T) {
	t.Setenv("FLEET_CHAT_RETRY_PATIENCE_MS", "400")
	t.Setenv("FLEETD_KEY_FILE", "")
	out, stderr, rc := runCLI(t, "", "chat", "read", "--room", "main", "--sock", "/nonexistent/fleetd.sock", "--timeout", "300")
	if rc == 0 {
		t.Fatalf("rc=0 stdout=%q: a read with no key must not succeed", out)
	}
	if out != "" {
		t.Fatalf("stdout=%q: nothing must be printed", out)
	}
	if strings.Contains(stderr, "did not answer") || strings.Contains(stderr, "Ask again") {
		t.Fatalf("stderr=%q: a read that never asked must keep the old line, not the new one", stderr)
	}
	if !strings.Contains(stderr, "fleetc:") || !strings.Contains(stderr, "no seat key") {
		t.Fatalf("stderr=%q: want the old fleetc line naming the missing seat key", stderr)
	}
}
