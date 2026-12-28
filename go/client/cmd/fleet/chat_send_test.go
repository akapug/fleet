package main

import (
	"encoding/hex"
	"net"
	"os"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// chatSendFront is a fake fleetd that keeps each chat.post_prepare a seat sent, so a test reads the verb and the words
// that went with it.
type chatSendFront struct {
	mu       sync.Mutex
	prepared []map[string]any
}

func (f *chatSendFront) serve(t *testing.T) string {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "send")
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
				proto.WriteFrame(conn, f.answer(request))
			}(conn)
		}
	}()
	return path
}

func (f *chatSendFront) answer(request map[string]any) map[string]any {
	switch request["op"] {
	case "chat.post_prepare":
		f.mu.Lock()
		f.prepared = append(f.prepared, request)
		f.mu.Unlock()
		id, _ := request["id"].(string)
		return map[string]any{"ok": true, "data": map[string]any{
			"row": map[string]any{"id": id, "from": "seat-a", "text": "hello"}, "room": "standing", "typed": false, "to": nil,
			"sign_hex": hex.EncodeToString([]byte("arc-chat-row/1\n{}")), "notes": []string{}, "rc": 0}}
	case "chat.post":
		return map[string]any{"ok": true, "data": map[string]any{"lines": []string{"posted to standing"}, "notes": []string{},
			"rc": 0, "room": "standing", "wrote": true}}
	}
	return map[string]any{"ok": false, "error": "unknown_op"}
}

func (f *chatSendFront) last(t *testing.T) map[string]any {
	t.Helper()
	f.mu.Lock()
	defer f.mu.Unlock()
	if len(f.prepared) != 1 {
		t.Fatalf("wanted one chat.post_prepare, got %d", len(f.prepared))
	}
	return f.prepared[0]
}

// argWords reads the words a prepare carried as args.
func argWords(request map[string]any) []string {
	raw, _ := request["args"].([]any)
	out := make([]string, 0, len(raw))
	for _, word := range raw {
		s, _ := word.(string)
		out = append(out, s)
	}
	return out
}

func TestChatSendIsAPostToItsRoom(t *testing.T) {
	if _, ok := routeHandlers["fleet chat send"]; !ok {
		t.Fatal("routeHandlers has no fleet chat send")
	}
	t.Setenv("XDG_RUNTIME_DIR", t.TempDir())
	front := &chatSendFront{}
	sock := front.serve(t)
	stdout, stderr, rc := runCLI(t, "", "chat", "send", "--key-file", writeSeatKey(t), "--sock", sock, "standing", "hello")
	if rc != 0 {
		t.Fatalf("chat send rc %d stderr %q", rc, stderr)
	}
	prepared := front.last(t)
	if prepared["verb"] != "post" {
		t.Fatalf("chat send went out as verb %v, want the post verb", prepared["verb"])
	}
	want := []string{"--room", "standing", "hello"}
	if got := argWords(prepared); !slices.Equal(got, want) {
		t.Fatalf("chat send args %v, want %v (stdout %q stderr %q)", got, want, stdout, stderr)
	}
}

// A call that already names its room keeps it: its first word is not then a room.
func TestChatSendKeepsAnExplicitRoom(t *testing.T) {
	t.Setenv("XDG_RUNTIME_DIR", t.TempDir())
	front := &chatSendFront{}
	sock := front.serve(t)
	if _, stderr, rc := runCLI(t, "", "chat", "send", "--key-file", writeSeatKey(t), "--sock", sock, "--room", "ops", "hello"); rc != 0 {
		t.Fatalf("chat send rc %d stderr %q", rc, stderr)
	}
	if got := argWords(front.last(t)); !slices.Equal(got, []string{"--room", "ops", "hello"}) {
		t.Fatalf("chat send --room args %v, want [--room ops hello]", got)
	}
}

// The bare help ask names, whole, the post the call becomes.
func TestChatSendHelpNamesThePostItIs(t *testing.T) {
	usage := localUsage("fleet chat send")
	if !strings.Contains(usage, "fleet chat send ROOM TEXT") || !strings.Contains(usage, "fleet chat post --room ROOM TEXT") {
		t.Fatalf("usage does not name the post: %q", usage)
	}
}
