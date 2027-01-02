package fabclient

import (
	"net"
	"os"
	"path/filepath"
	"testing"
)

func TestJobListMineResolvesRenamedSeat(t *testing.T) {
	fleetHome := filepath.Join(t.TempDir(), "fleet")
	stateDir := filepath.Join(fleetHome, "_global", ".state")
	if err := os.MkdirAll(stateDir, 0o755); err != nil {
		t.Fatal(err)
	}
	lineage := `{"v":1,"by_name":{"fleet-demobc-claude-32":"a1","fleet-demobd-claude":"a1"},"actors":{"a1":{"canonical_name":"fleet-demobd-claude","aliases":["fleet-demobc-claude-32"]}}}`
	if err := os.WriteFile(filepath.Join(stateDir, "actors.json"), []byte(lineage), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_HOME", fleetHome)
	t.Setenv("FLEET_CHAT_NAME", "fleet-demobc-claude-32")

	root := filepath.Join(t.TempDir(), "client-root")
	var gotSeat any
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] != "job.list" {
			return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
		}
		gotSeat = req["seat"]
		return map[string]any{
			"ok":      true,
			"jobs":    []any{},
			"filters": map[string]any{"seat": req["seat"]},
		}, true
	})

	code, _, stderr := captureRouted([]string{"job", "list", "--mine", "--client-root", root})
	if code != 0 {
		t.Fatalf("fab job list --mine exited %d: %s", code, stderr)
	}
	if gotSeat != "fleet-demobd-claude" {
		t.Fatalf("job.list seat = %v, want fleet-demobd-claude", gotSeat)
	}
}
