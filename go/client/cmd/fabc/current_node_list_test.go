package main

import (
	"fmt"
	"strings"
	"testing"
)

func TestNodeListAsksNodeListNotDrain(t *testing.T) {
	const availableBytes int64 = (2 << 30) + (1 << 29) + 1
	var asked []string
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		asked = append(asked, op)
		return map[string]any{"ok": true, "nodes": []any{
			map[string]any{"node": "box-a", "up": true, "jobs": "0", "threads": "4", "load": "0.1",
				"memory_available_bytes": availableBytes, "disk_free_mb": "2000", "hot_on": "0", "scratch_free_mb": "500"},
		}}
	})
	code, stdout, stderr := captureLogCommand(t, "node", "list")
	if code != 0 {
		t.Fatalf("node list exit %d: %s", code, stderr)
	}
	if len(asked) != 1 || asked[0] != "node.list" {
		t.Fatalf("asked %v, want one node.list", asked)
	}
	_, rows, _ := strings.Cut(stdout, "\n")
	if cells := strings.Fields(rows); len(cells) < 5 || cells[0] != "box-a" || cells[4] != "3" {
		t.Fatalf("node list did not round the bytes directly to 3 GB:\n%s", stdout)
	}
	// --json is the list's own flag, passed through to the lister, and never a drain option.
	asked = asked[:0]
	code, stdout, stderr = captureLogCommand(t, "node", "list", "--json")
	if code != 0 {
		t.Fatalf("node list --json exit %d: %s", code, stderr)
	}
	if len(asked) != 1 || asked[0] != "node.list" {
		t.Fatalf("asked %v, want one node.list", asked)
	}
	if !strings.Contains(stdout, fmt.Sprintf(`"memory_available_bytes": %d`, availableBytes)) || strings.Contains(stdout, `"mem_free_mb"`) {
		t.Fatalf("node list --json must preserve the exact byte field without a legacy alias: %s", stdout)
	}
}
