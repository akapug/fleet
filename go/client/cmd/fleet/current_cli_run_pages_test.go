package main


import (
	"net"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestServeCLIPagesLargeAnswer(t *testing.T) {
	qDomain := map[string]any{"prefix": "fleet q", "writer": "new", "reads": []string{"fleet q"}}
	part1 := `{"traceEvents":"` + strings.Repeat("a", 128)
	part2 := strings.Repeat("b", 128) + "\"}\n"
	run := runRoutedVerb(t, "fleet q", "q", qDomain, 2000, []string{"q", "trace", "--since", "6h", "--json"}, func(c net.Conn, req map[string]any) {
		switch req["op"] {
		case "cli.run":
			if req["pages"] != true {
				_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": "response_too_large", "detail": "client did not ask for pages"})
				return
			}
			_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{
				"page":        part1,
				"next_cursor": "cur1",
			}})
		case "page.next":
			if req["cursor"] != "cur1" {
				_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": "page_expired"})
				return
			}
			_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{
				"page":        part2,
				"next_cursor": nil,
				"rest":        map[string]any{"lines": []string{}, "notes": []string{"paged-note"}, "rc": 0},
			}})
		}
	})
	if run.code != 0 || run.out != part1+part2 || !strings.Contains(run.errOut, "paged-note") {
		t.Fatalf("paged fleet q: code=%d out=%q err=%q, want exit 0 with joined pages and note", run.code, run.out, run.errOut)
	}
	if len(run.rows) != 0 {
		t.Fatalf("paged fleet q wrote hooks-unanswered rows: %v", run.rows)
	}
}

func TestServeCLIPageUnreadIsSilence(t *testing.T) {
	qDomain := map[string]any{"prefix": "fleet q", "writer": "new", "reads": []string{"fleet q"}}
	run := runRoutedVerb(t, "fleet q", "q", qDomain, 2000, []string{"q", "trace", "--since", "6h", "--json"}, func(c net.Conn, req map[string]any) {
		if req["op"] == "cli.run" {
			_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{
				"page":        `{"traceEvents":"partial`,
				"next_cursor": "cur-drop",
			}})
		}
		// On page.next, return immediately so the connection drops without answering.
	})
	if run.code != 2 || !strings.Contains(run.errOut, "incomplete") {
		t.Fatalf("mid-page drop: code=%d err=%q, want exit 2 saying incomplete", run.code, run.errOut)
	}
	if len(run.rows) != 1 || run.rows[0]["why"] != "route_no_answer" || run.rows[0]["event"] != "fleet q" {
		t.Fatalf("mid-page drop: rows=%v, want 1 route_no_answer row for fleet q", run.rows)
	}
}
