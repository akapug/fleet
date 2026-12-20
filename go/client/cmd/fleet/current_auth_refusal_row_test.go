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

type refusalRun struct {
	asked       []string
	out, errOut string
	code        int
	rows        []map[string]any
}

// runRoutedRefusal plants a release whose routes.json routes `fleet seat identity-status` to this client, and a fake
// front on the table's fleet socket that answers the arrived cli.run request with reply. The client runs with a key
// file (so it dials and sends the request). It returns the request's words, the client's output and exit code, and
// the rows of the state root's hooks-unanswered.jsonl.
func runRoutedRefusal(t *testing.T, reply map[string]any) refusalRun {
	t.Helper()
	table := testTable("new")
	verb := "fleet seat identity-status"
	table["routes"] = map[string]string{verb: "new"}
	table["domains"] = map[string]any{"seat": map[string]any{"prefix": "fleet seat", "writer": "new"}}
	table["services"] = map[string]any{"fleetd": map[string]any{"product": "fleet",
		"socket": "fleetd-front/run/fleetd.sock", "timeout_ms": 2000}}
	_, entry := plantPair(t, buildClient(t), table)
	home, err := os.MkdirTemp("", "ar")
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
	t.Cleanup(func() { ln.Close() })
	asked := make(chan []string, 1)
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
		var hello map[string]any
		if proto.ReadFrame(conn, &hello) != nil {
			return
		}
		if proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version, "server": "fake-front",
			"min_proto": 1, "max_proto": 1, "domain_id": "test-domain", "challenge": "test-challenge"}) != nil {
			return
		}
		var req map[string]any
		if proto.ReadFrame(conn, &req) != nil {
			return
		}
		var words []string
		if raw, ok := req["words"].([]any); ok {
			for _, w := range raw {
				if s, ok := w.(string); ok {
					words = append(words, s)
				}
			}
		}
		asked <- words
		_ = proto.WriteFrame(conn, reply)
	}()
	run := refusalRun{}
	run.out, run.errOut, run.code = runEntry(t, home, entry, []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)},
		"seat", "identity-status", "--json")
	select {
	case run.asked = <-asked:
	case <-time.After(200 * time.Millisecond):
	}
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

// TestAuthRefusalIsNoUnansweredRow: the front answered the call with an authentication refusal; that answered
// refusal is not a hook NO ANSWER, so no hooks-unanswered row is written (exit 2 and the refusal on stderr stay).
func TestAuthRefusalIsNoUnansweredRow(t *testing.T) {
	for _, code := range []string{"authentication_required", "authentication_failed", "authority_lost",
		"authority_unconfirmed", "identity_snapshot_stale", "identity_snapshot_unconfirmed"} {
		run := runRoutedRefusal(t, map[string]any{"ok": false, "error": code, "detail": "refused for the test"})
		if run.code != 2 || !strings.Contains(run.errOut, code) {
			t.Errorf("%s: code=%d stderr=%q, want exit 2 naming the refusal", code, run.code, run.errOut)
		}
		if len(run.asked) < 2 || run.asked[0] != "seat" || run.asked[1] != "identity-status" {
			t.Errorf("%s: request words %v, want the seat identity-status cli.run", code, run.asked)
		}
		if len(run.rows) != 0 {
			t.Errorf("%s: an answered authentication refusal wrote a NO ANSWER row: %v", code, run.rows)
		}
	}
}

// TestMissingRouteStillWritesUnansweredRow: the front has no such route (not_implemented / unsupported_operation):
// the call was not answered, so it still writes its one route_no_answer row naming the verb.
func TestMissingRouteStillWritesUnansweredRow(t *testing.T) {
	for _, code := range []string{"not_implemented", "unsupported_operation"} {
		run := runRoutedRefusal(t, map[string]any{"ok": false, "error": code, "detail": "no route for the test"})
		if run.code != 2 {
			t.Errorf("%s: code=%d, want exit 2", code, run.code)
		}
		if len(run.rows) != 1 || run.rows[0]["why"] != "route_no_answer" || run.rows[0]["event"] != "fleet seat identity-status" {
			t.Fatalf("%s: want one route_no_answer row for fleet seat identity-status, got %v", code, run.rows)
		}
		if detail, _ := run.rows[0]["detail"].(string); !strings.Contains(detail, code) {
			t.Errorf("%s: row detail %q does not name the refusal", code, detail)
		}
	}
}
