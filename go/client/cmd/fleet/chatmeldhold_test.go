package main

import (
	"encoding/hex"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// meldSayFront is a fleetd that answers one `chat.meld` and records the body it was handed, so a test reads what a
// `meld say` sent. A say with no body sends no body field; one with a body sends it, as fleetd's door reads it.
type meldSayFront struct {
	mu     sync.Mutex
	bodies []any
	saw    bool
}

func (f *meldSayFront) serve(t *testing.T) string {
	t.Helper()
	short, err := os.MkdirTemp("/tmp", "ms")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(short) })
	sockPath := filepath.Join(short, "fleetd.sock")
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				c.SetDeadline(time.Now().Add(5 * time.Second))
				var hello, req map[string]any
				if proto.ReadFrame(c, &hello) != nil ||
					proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version, "server": "fake/0.1",
						"min_proto": 1, "max_proto": 1, "domain_id": "fake-domain", "challenge": "fake-challenge"}) != nil ||
					proto.ReadFrame(c, &req) != nil {
					return
				}
				f.mu.Lock()
				f.saw = true
				if body, ok := req["body"]; ok {
					f.bodies = append(f.bodies, body)
				}
				f.mu.Unlock()
				row := map[string]any{"id": "abcdefabcdef", "from": "seat-a", "text": "[MELD e:1] HOLD"}
				post := map[string]any{"row": row, "room": "meld-1", "sign_hex": hex.EncodeToString([]byte("arc-chat-row/1\n{}"))}
				data := map[string]any{"lines": []string{"said"}, "notes": []string{}, "rc": 0, "posts": []any{post}}
				_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": data})
			}(conn)
		}
	}()
	return sockPath
}

func TestMeldSayHeredocPostsItsBody(t *testing.T) {
	t.Setenv("XDG_RUNTIME_DIR", t.TempDir())
	front := &meldSayFront{}
	sock := front.serve(t)
	_, stderr, rc := runCLI(t, "the hold's whole reason\n", "chat", "meld", "--sock", sock,
		"--key-file", writeSeatKey(t), "say", "meld-1", "--marker", "HOLD", "--class", "follow-up", "--hold-why", "in-progress")
	if rc != 0 {
		t.Fatalf("meld say heredoc rc %d stderr %q", rc, stderr)
	}
	if len(front.bodies) != 1 {
		t.Fatalf("meld say heredoc: wanted one body, got %v", front.bodies)
	}
	body, _ := front.bodies[0].(string)
	if !strings.Contains(body, "the hold's whole reason") {
		t.Fatalf("meld say heredoc body %q lost the heredoc's text", body)
	}
}

func TestMeldSayWordsHoldRefusalAndMarkerNeedingNoText(t *testing.T) {
	t.Setenv("XDG_RUNTIME_DIR", t.TempDir())
	front := &meldSayFront{}
	sock := front.serve(t)
	key := writeSeatKey(t)
	if _, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", sock, "--key-file", key,
		"say", "meld-1", "--marker", "HOLD", "--class", "follow-up", "the", "hold", "reason"); rc != 0 {
		t.Fatalf("meld say words rc %d stderr %q", rc, stderr)
	}
	if len(front.bodies) != 0 {
		t.Fatalf("meld say words: no body expected, got %v", front.bodies)
	}
	if _, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", sock, "--key-file", key,
		"say", "meld-1", "--marker", "HOLD", "--class", "follow-up", "--hold-why", "in-progress"); rc != 2 ||
		!strings.Contains(stderr, "HOLD") || !strings.Contains(stderr, "nothing was sent") {
		t.Fatalf("meld say HOLD with no text: rc %d stderr %q", rc, stderr)
	}
	if _, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", sock, "--key-file", key,
		"say", "meld-1", "--marker", "DONE"); rc != 0 {
		t.Fatalf("meld say DONE with no text: rc %d stderr %q", rc, stderr)
	}
}
