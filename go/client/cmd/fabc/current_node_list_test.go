package main

import (
	"testing"
)

func TestNodeListAsksNodeListNotDrain(t *testing.T) {
	var asked []string
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		asked = append(asked, op)
		return map[string]any{"ok": true, "nodes": []any{
			map[string]any{"node": "box-a", "up": true, "jobs": "0", "threads": "4", "load": "0.1",
				"mem_free_mb": "1000", "disk_free_mb": "2000", "hot_on": "0", "scratch_free_mb": "500"},
		}}
	})
	if code := run([]string{"node", "list"}); code != 0 {
		t.Fatalf("node list exit %d", code)
	}
	if len(asked) != 1 || asked[0] != "node.list" {
		t.Fatalf("asked %v, want one node.list", asked)
	}
	// --json is the list's own flag, passed through to the lister, and never a drain option.
	asked = asked[:0]
	if code := run([]string{"node", "list", "--json"}); code != 0 {
		t.Fatalf("node list --json exit %d", code)
	}
	if len(asked) != 1 || asked[0] != "node.list" {
		t.Fatalf("asked %v, want one node.list", asked)
	}
}
