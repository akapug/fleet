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

// dedupeFront is a fake fleetd that keeps the rows it commits and dedupes a seat's own row by id, as both fronts do
// (fleetd/chatread/post.py _commit_append; fleetd-chat chain::commit_append). While lie is set, a commit that stores its row
// answers work_saturated anyway: the 12-02 20:23Z shape, a post that said NOT STORED after it had stored.
type dedupeFront struct {
	mu   sync.Mutex
	rows []string // the ids committed, in order, once each
	ids  []string // the id each prepare carried
	lie  bool
}

func (f *dedupeFront) serve(t *testing.T) string {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "dd")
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

func (f *dedupeFront) answer(request map[string]any) map[string]any {
	f.mu.Lock()
	defer f.mu.Unlock()
	switch request["op"] {
	case "chat.post_prepare":
		id, _ := request["id"].(string)
		f.ids = append(f.ids, id)
		return map[string]any{"ok": true, "data": map[string]any{
			"row": map[string]any{"id": id, "from": "seat-a", "text": "WITHDRAWN"}, "room": "main", "typed": false, "to": nil,
			"sign_hex": hex.EncodeToString([]byte("arc-chat-row/1\n{}")), "notes": []string{}, "rc": 0}}
	case "chat.post":
		row, _ := request["row"].(map[string]any)
		id, _ := row["id"].(string)
		wrote := true
		for _, have := range f.rows {
			if have == id {
				wrote = false
			}
		}
		if wrote {
			f.rows = append(f.rows, id)
		}
		if f.lie {
			return map[string]any{"ok": false, "error": "work_saturated", "detail": "busy: fast lane queue"}
		}
		return map[string]any{"ok": true, "data": map[string]any{"lines": []string{"posted " + id + " to main"}, "notes": []string{},
			"rc": 0, "room": "main", "wrote": wrote}}
	}
	return map[string]any{"ok": false, "error": "unknown_op"}
}

// 12-02 20:23Z: under saturation a post said NOT STORED (or timed out) after it had stored, the caller reran it, and each rerun
// minted a fresh row id, so one WITHDRAWN row was stored 4x. A rerun of the same post keeps its row id, so it is stored once.
func TestARerunOfAPostThatSaidNotStoredStoresItOnce(t *testing.T) {
	t.Setenv("XDG_RUNTIME_DIR", t.TempDir())
	front := &dedupeFront{lie: true}
	sock := front.serve(t)
	key := writeSeatKey(t)
	post := func(words ...string) (string, string, int) {
		return runCLI(t, "", append([]string{"chat", "post", "--sock", sock, "--key-file", key}, words...)...)
	}
	for i := 0; i < 3; i++ {
		_, stderr, rc := post("WITHDRAWN")
		if rc == 0 || !strings.Contains(stderr, "NOT STORED") {
			t.Fatalf("run %d: rc %d stderr %q: the lying front's answer must still read NOT STORED", i, rc, stderr)
		}
	}
	front.mu.Lock()
	front.lie = false
	front.mu.Unlock()
	stdout, stderr, rc := post("WITHDRAWN")
	front.mu.Lock()
	rows, ids := append([]string(nil), front.rows...), append([]string(nil), front.ids...)
	front.mu.Unlock()
	if len(rows) != 1 {
		t.Fatalf("four runs of one post stored %d rows %v (prepared ids %v), want 1", len(rows), rows, ids)
	}
	if rc != 0 || !strings.Contains(stderr, "already stored by an earlier run") {
		t.Fatalf("confirming run: rc %d stdout %q stderr %q", rc, stdout, stderr)
	}
	for _, id := range ids {
		if id != ids[0] {
			t.Fatalf("a rerun minted a new row id: %v", ids)
		}
	}
	// Confirmed stored, the intent is over: the same words again are a new post, and other words were never the same post.
	if _, stderr, rc := post("WITHDRAWN"); rc != 0 {
		t.Fatalf("a repeat after a confirmed store: rc %d stderr %q", rc, stderr)
	}
	if _, stderr, rc := post("other words"); rc != 0 {
		t.Fatalf("other words: rc %d stderr %q", rc, stderr)
	}
	front.mu.Lock()
	defer front.mu.Unlock()
	if len(front.rows) != 3 || front.rows[1] == front.rows[0] || front.rows[2] == front.rows[1] {
		t.Fatalf("rows %v: a repeat after a confirmed store and a different post are each a new row", front.rows)
	}
}

// An intent past its window is a new post: a stale record never pins tomorrow's identical words to yesterday's row.
func TestAStaleIntentIsANewPost(t *testing.T) {
	t.Setenv("XDG_RUNTIME_DIR", t.TempDir())
	first, err := chatIntentFor("digest-a")
	if err != nil || first.rerun {
		t.Fatalf("first %+v %v", first, err)
	}
	again, err := chatIntentFor("digest-a")
	if err != nil || !again.rerun || again.id != first.id {
		t.Fatalf("rerun %+v %v, want id %s", again, err, first.id)
	}
	old := time.Now().Add(-2 * chatIntentWindow)
	if err := os.Chtimes(first.path, old, old); err != nil {
		t.Fatal(err)
	}
	later, err := chatIntentFor("digest-a")
	if err != nil || later.rerun || later.id == first.id {
		t.Fatalf("stale %+v %v: want a fresh id", later, err)
	}
	later.stored()
	if _, err := os.Stat(later.path); !os.IsNotExist(err) {
		t.Fatalf("a stored intent is removed: %v", err)
	}
}
