package main

import (
	"strings"
	"testing"
)

func TestBookCardsOnly(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		return map[string]any{"ok": true, "until": 7300,
			"book":    map[string]any{"id": "b1", "state": "ACTIVE"},
			"booking": map[string]any{"cards_only": op == "node.book" && fields["purpose"] == "cards=gpu-0 battery"}}
	})
	code, out, err := captureLogCommand(t, "book", "node-a", "--hours", "1", "--purpose", "cards=gpu-0 battery")
	if code != 0 || !strings.Contains(out, "cards only") || strings.Contains(out, "is refused") || strings.Contains(out, "pinned one waits") {
		t.Fatalf("cards-only booking: exit %d, stdout=%q stderr=%q", code, out, err)
	}
}
