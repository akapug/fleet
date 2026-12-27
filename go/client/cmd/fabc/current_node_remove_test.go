package main

import (
	"strings"
	"testing"
)

// fab node remove asks fabd's node.remove for that one node, takes none of the drain's options, and says a refusal as fabd
// gave it (the inventory row, the job, the booking), with a refusal's exit.
func TestNodeRemoveAsksFabdOnce(t *testing.T) {
	var asked []map[string]any
	reply := map[string]any{"ok": true, "removed": true}
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		if op != "node.remove" {
			t.Errorf("unexpected op %s", op)
		}
		asked = append(asked, fields)
		return reply
	})
	if code := run([]string{"node", "remove", "box-a"}); code != 0 {
		t.Fatalf("remove exit %d", code)
	}
	if len(asked) != 1 || asked[0]["node"] != "box-a" {
		t.Fatalf("asked %v", asked)
	}
	reply = map[string]any{"ok": false, "error": "CONFLICT", "detail": "box-a stays: the node inventory still names it"}
	if code := run([]string{"node", "remove", "box-a"}); code == 0 {
		t.Fatal("a refused removal exited 0")
	}
	before := len(asked)
	for _, argv := range [][]string{{"node", "remove"}, {"node", "remove", "box-a", "--within", "5"}, {"node", "remove", "box-a", "--gen", "d1"}} {
		if code := run(argv); code == 0 {
			t.Errorf("%v exited 0", argv)
		}
	}
	if len(asked) != before {
		t.Fatalf("a malformed line reached fabd: %v", asked[before:])
	}
	if !strings.Contains(helpText, "fab node remove NODE") || !strings.Contains(nodeUsage, "fab node remove NODE") {
		t.Fatal("the help leaves out fab node remove")
	}
}
