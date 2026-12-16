package sock

import (
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// pagedServer answers each connection's one request with the next of replies (nil: close without answering), and sends
// every request it read to seen.
func pagedServer(t *testing.T, replies []map[string]any) (string, chan map[string]any) {
	t.Helper()
	// A short directory: t.TempDir() under a job's TMPDIR, with this test's name in it, passes sun_path.
	dir, err := os.MkdirTemp("/tmp", "pg")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	path := filepath.Join(dir, "f.sock")
	ln, err := net.Listen("unix", path)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	seen := make(chan map[string]any, len(replies))
	go func() {
		for _, reply := range replies {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			var hello map[string]any
			proto.ReadFrame(conn, &hello)
			proto.WriteFrame(conn, map[string]any{"ok": true, "proto": 1, "min_proto": 1, "max_proto": 1, "domain_id": "d", "challenge": "c"})
			var req map[string]any
			proto.ReadFrame(conn, &req)
			seen <- req
			if reply != nil {
				proto.WriteFrame(conn, reply)
			}
			conn.Close()
		}
	}()
	return path, seen
}

func pagedCall(t *testing.T, path string) (proto.Response, string, error) {
	t.Helper()
	c, err := Dial(path, 2*time.Second)
	if err != nil {
		t.Fatal(err)
	}
	defer c.Close()
	var out strings.Builder
	resp, err := c.CallPaged(proto.Request{Op: "task.list", Fields: map[string]any{"args": []string{"--json"}}}, 2*time.Second, &out)
	return resp, out.String(), err
}

func TestCallPagedFollowsTheCursorAndReturnsTheRest(t *testing.T) {
	rest := map[string]any{"stdout": "", "stderr": "a note\n", "exit": 0}
	path, seen := pagedServer(t, []map[string]any{
		{"ok": true, "data": map[string]any{"page": "[{\"id\": 1}, ", "next_cursor": "c1"}},
		{"ok": true, "data": map[string]any{"page": "{\"id\": 2}]", "next_cursor": nil, "rest": rest}},
	})
	resp, out, err := pagedCall(t, path)
	if err != nil || !resp.OK {
		t.Fatalf("CallPaged: %v %+v", err, resp)
	}
	if out != `[{"id": 1}, {"id": 2}]` {
		t.Fatalf("pages printed %q", out)
	}
	var got map[string]any
	if err := json.Unmarshal(resp.Data, &got); err != nil || got["stderr"] != "a note\n" || got["stdout"] != "" {
		t.Fatalf("rest %s (%v)", resp.Data, err)
	}
	first, next := <-seen, <-seen
	if first["op"] != "task.list" || first["pages"] != true {
		t.Fatalf("first request %v does not ask for pages", first)
	}
	if next["op"] != "page.next" || next["cursor"] != "c1" || len(next) != 2 {
		t.Fatalf("follow request %v", next)
	}
}

func TestCallPagedReturnsAWholeAnswerAsItCame(t *testing.T) {
	path, _ := pagedServer(t, []map[string]any{{"ok": true, "data": map[string]any{"stdout": "[]\n", "stderr": "", "exit": 0}}})
	resp, out, err := pagedCall(t, path)
	if err != nil || !resp.OK || out != "" || !strings.Contains(string(resp.Data), `"stdout":"[]\n"`) {
		t.Fatalf("whole answer: %v %q %s", err, out, resp.Data)
	}
}

// Once a page is printed a lost next page is no miss: a miss runs the verb on the old release, which prints it all again.
func TestCallPagedSaysTheOutputIsIncompleteWhenANextPageIsLost(t *testing.T) {
	path, _ := pagedServer(t, []map[string]any{
		{"ok": true, "data": map[string]any{"page": "[1, ", "next_cursor": "c1"}},
		nil,
	})
	resp, out, err := pagedCall(t, path)
	if err != nil || resp.OK || resp.Error != "page_unread" || !strings.Contains(resp.Text(), "incomplete") || out != "[1, " {
		t.Fatalf("lost page: %v %+v %q", err, resp, out)
	}
	path, _ = pagedServer(t, []map[string]any{
		{"ok": true, "data": map[string]any{"page": "[1, ", "next_cursor": "c1"}},
		{"ok": false, "error": "page_expired"},
	})
	resp, _, err = pagedCall(t, path)
	if err != nil || resp.OK || resp.Error != "page_expired" || !strings.Contains(resp.Text(), "incomplete") {
		t.Fatalf("expired page: %v %+v", err, resp)
	}
}
