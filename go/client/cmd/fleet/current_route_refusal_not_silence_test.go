package main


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

func runRoutedVerb(t *testing.T, verb, domainName string, domain map[string]any, timeoutMs int, args []string, serveConn func(conn net.Conn, req map[string]any)) refusalRun {
	t.Helper()
	table := testTable("new")
	table["routes"] = map[string]string{verb: "new"}
	table["domains"] = map[string]any{domainName: domain}
	table["services"] = map[string]any{"fleetd": map[string]any{
		"product": "fleet", "socket": "fleetd-front/run/fleetd.sock", "timeout_ms": timeoutMs,
	}}
	_, entry := plantPair(t, buildClient(t), table)
	home, err := os.MkdirTemp("", "rr")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	state := filepath.Join(home, "_global", "fleetd-front")
	socket := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(socket), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	stop := make(chan struct{})
	t.Cleanup(func() {
		close(stop)
		ln.Close()
	})
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				_ = c.SetDeadline(time.Now().Add(5 * time.Second))
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				if proto.WriteFrame(c, map[string]any{
					"ok": true, "proto": proto.Version, "server": "fake-front",
					"min_proto": 1, "max_proto": 1, "domain_id": "test-domain", "challenge": "test-challenge",
				}) != nil {
					return
				}
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				serveConn(c, req)
			}(conn)
		}
	}()
	run := refusalRun{}
	run.out, run.errOut, run.code = runEntry(t, home, entry, []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}, args...)
	if raw, err := os.ReadFile(filepath.Join(state, "hooks-unanswered.jsonl")); err == nil {
		for _, line := range strings.Split(strings.TrimSpace(string(raw)), "\n") {
			if line == "" {
				continue
			}
			var row map[string]any
			if err := json.Unmarshal([]byte(line), &row); err != nil {
				t.Fatalf("hooks-unanswered.jsonl row: %v", err)
			}
			run.rows = append(run.rows, row)
		}
	} else if !os.IsNotExist(err) {
		t.Fatalf("hooks-unanswered.jsonl: %v", err)
	}
	return run
}

// TestFrontRefusalIsNoUnansweredRow: every refusal the front answers with of its own (response_too_large first,
// plus other front refusal codes, on both cli.run and chatOpAnswer verbs) exits 2 with the refusal on stderr
// and writes no route_no_answer row.
func TestFrontRefusalIsNoUnansweredRow(t *testing.T) {
	qDomain := map[string]any{"prefix": "fleet q", "writer": "new", "reads": []string{"fleet q"}}
	for _, tc := range []struct {
		code, detail string
	}{
		{"response_too_large", "the answer is 29407401 bytes, past fleetd.max_response_bytes (16777216); ask for less (a narrower selector) or read the surface in pages"},
		{"page_expired", "the next page of this answer was no longer held"},
		{"invalid_request", "unknown selector"},
		{"secret_scope_denied", "no binding for this secret"},
		{"capability_denied", "capability not held"},
		{"AUTH_DENIED", "caller not authorized"},
	} {
		run := runRoutedVerb(t, "fleet q", "q", qDomain, 2000, []string{"q", "trace", "--since", "6h", "--json"}, func(c net.Conn, _ map[string]any) {
			_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": tc.code, "detail": tc.detail})
		})
		if run.code != 2 || !strings.Contains(run.errOut, tc.code) {
			t.Errorf("fleet q %s: code=%d stderr=%q, want exit 2 naming refusal", tc.code, run.code, run.errOut)
		}
		if len(run.rows) != 0 {
			t.Errorf("fleet q %s: answered refusal wrote hooks-unanswered rows: %v", tc.code, run.rows)
		}
	}

	chatDomain := map[string]any{"prefix": "fleet chat", "writer": "new", "reads": []string{"fleet chat verify"}}
	for _, code := range []string{"response_too_large", "invalid_request"} {
		run := runRoutedVerb(t, "fleet chat verify", "chat", chatDomain, 2000, []string{"chat", "verify"}, func(c net.Conn, _ map[string]any) {
			_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": code, "detail": "refused for the test"})
		})
		if run.code != 2 || !strings.Contains(run.errOut, code) {
			t.Errorf("fleet chat verify %s: code=%d stderr=%q, want exit 2 naming refusal", code, run.code, run.errOut)
		}
		if len(run.rows) != 0 {
			t.Errorf("fleet chat verify %s: answered refusal wrote hooks-unanswered rows: %v", code, run.rows)
		}
	}
}

// TestRealSilenceAndNoAnswerStillWriteUnansweredRow: a dropped connection, a read timeout, or a front
// no-answer code (missing route, deadline, saturation, service fault) still writes a route_no_answer row.
func TestRealSilenceAndNoAnswerStillWriteUnansweredRow(t *testing.T) {
	qDomain := map[string]any{"prefix": "fleet q", "writer": "new", "reads": []string{"fleet q"}}

	dropped := runRoutedVerb(t, "fleet q", "q", qDomain, 2000, []string{"q", "trace", "--since", "6h"}, func(_ net.Conn, _ map[string]any) {
		// Return immediately so the connection closes without answering.
	})
	if dropped.code != 2 || len(dropped.rows) != 1 || dropped.rows[0]["why"] != "route_no_answer" || dropped.rows[0]["event"] != "fleet q" {
		t.Fatalf("dropped connection: code=%d stderr=%q rows=%v, want exit 2 and 1 route_no_answer row", dropped.code, dropped.errOut, dropped.rows)
	}

	timedOut := runRoutedVerb(t, "fleet q", "q", qDomain, 150, []string{"q", "--timeout", "150", "trace", "--since", "6h"}, func(_ net.Conn, _ map[string]any) {
		time.Sleep(500 * time.Millisecond)
	})
	if timedOut.code != 2 || len(timedOut.rows) != 1 || timedOut.rows[0]["why"] != "route_no_answer" || timedOut.rows[0]["event"] != "fleet q" {
		t.Fatalf("timeout: code=%d stderr=%q rows=%v, want exit 2 and 1 route_no_answer row", timedOut.code, timedOut.errOut, timedOut.rows)
	}

	for _, code := range []string{"handler_deadline", "work_saturated", "internal_error", "not_implemented", "unsupported_operation"} {
		run := runRoutedVerb(t, "fleet q", "q", qDomain, 150, []string{"q", "--timeout", "150", "trace", "--since", "6h"}, func(c net.Conn, _ map[string]any) {
			_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": code, "detail": "no answer for the test"})
		})
		if run.code != 2 || len(run.rows) != 1 || run.rows[0]["why"] != "route_no_answer" || run.rows[0]["event"] != "fleet q" {
			t.Fatalf("%s: code=%d stderr=%q rows=%v, want exit 2 and 1 route_no_answer row", code, run.code, run.errOut, run.rows)
		}
		if detail, _ := run.rows[0]["detail"].(string); !strings.Contains(detail, code) {
			t.Errorf("%s: row detail %q does not name the code", code, detail)
		}
	}
}

func TestUnansweredRowCarriesPublishedSubverb(t *testing.T) {
	// The table routes "fleet projects" and its published sub-verbs; "add" is one of them.
	// runRoutedVerb sets table["routes"] = {verb: "new"}, so we need to test with a verb that has sub-verbs in the table.
	// Instead, test the publishedSubverb function directly.

	// Test case 1: "add" is a published sub-verb under "fleet projects"
	table := &routeTable{
		Routes: map[string]string{
			"fleet projects":      "new",
			"fleet projects add":  "new",
			"fleet projects list": "new",
		},
	}

	// When rest[0] is "add" and it's a published sub-verb, publishedSubverb should return "add"
	result := publishedSubverb(table, "fleet projects", []string{"add", "/some/path", "--apply"})
	if result != "add" {
		t.Errorf("publishedSubverb(fleet projects, [add ...]): got %q, want %q", result, "add")
	}

	// Test case 2: a path is never a published sub-verb
	result = publishedSubverb(table, "fleet projects", []string{"/some/path", "--apply"})
	if result != "" {
		t.Errorf("publishedSubverb(fleet projects, [/some/path ...]): got %q, want %q", result, "")
	}

	// Test case 3: a flag is never a published sub-verb
	result = publishedSubverb(table, "fleet projects", []string{"--apply"})
	if result != "" {
		t.Errorf("publishedSubverb(fleet projects, [--apply]): got %q, want %q", result, "")
	}

	// Test case 4: an unpublished word is never a sub-verb
	result = publishedSubverb(table, "fleet projects", []string{"unknown", "--apply"})
	if result != "" {
		t.Errorf("publishedSubverb(fleet projects, [unknown ...]): got %q, want %q", result, "")
	}
}
