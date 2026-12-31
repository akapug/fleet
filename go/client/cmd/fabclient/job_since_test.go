package fabclient

import (
	"net"
	"path/filepath"
	"strings"
	"testing"
)

func TestJobListSinceWalksEveryPageAndSaysWhetherItIsWhole(t *testing.T) {
	root := filepath.Join(t.TempDir(), "client-root")
	old := false
	startFakeServer(t, root, "project-p", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		reply := map[string]any{"ok": true, "jobs": []any{map[string]any{"job_id": "job_new"}}}
		if old {
			return reply, true // a fabd that predates since ignores it
		}
		reply["since"], reply["until"], reply["next_after"] = req["since"], 1797882980, []any{1797882900, "job_new"}
		if req["after"] != nil {
			reply["jobs"], reply["next_after"] = []any{map[string]any{"job_id": "job_old"}}, nil
		}
		return reply, true
	})
	run := func(more ...string) (int, string, string) {
		return captureRun(append([]string{"job", "list", "--since", "7d", "--client-root", root}, more...))
	}
	if code, out, said := run(); code != 0 || !strings.Contains(out, "job_new") || !strings.Contains(out, "job_old") || !strings.Contains(said, "2 listed, whole") {
		t.Fatalf("two pages: code=%d out=%q said=%q", code, out, said)
	}
	if code, out, said := run("--limit", "1"); code != 0 || strings.Contains(out, "job_old") || !strings.Contains(said, "NOT whole: cut at --limit 1") {
		t.Fatalf("cut at the limit: code=%d out=%q said=%q", code, out, said)
	}
	old = true
	if code, out, said := run(); code == 0 || out != "" || !strings.Contains(said, "does not read --since") {
		t.Fatalf("an old fabd: code=%d out=%q said=%q", code, out, said)
	}
}
