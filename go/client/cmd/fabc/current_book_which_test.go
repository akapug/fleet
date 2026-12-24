package main

import (
	"strings"
	"testing"
)

// A node may have several bookings: end, started and touch pass on the one their caller names.
func TestBookVerbsNameTheirBooking(t *testing.T) {
	var got map[string]any
	setupEnv(t, func(_ string, fields map[string]any) map[string]any {
		got = fields
		return map[string]any{"ok": true, "until": 7300, "book": map[string]any{"id": "b2", "holder": "seat-one", "state": "ACTIVE"}}
	})
	for _, verb := range [][]string{{"end"}, {"started"}, {"touch", "--why", "a copy"}} {
		code, out, err := captureLogCommand(t, append([]string{"book", "node-a", verb[0], "--id", "b2"}, verb[1:]...)...)
		if code != 0 || !strings.Contains(out, "book=b2") || got["action"] != verb[0] || got["id"] != "b2" {
			t.Fatalf("%s --id: exit %d, sent %v, stdout=%q stderr=%q", verb[0], code, got, out, err)
		}
		code, _, err = captureLogCommand(t, append(append([]string{"book", "node-a"}, verb...), "--holder", "seat-one")...)
		if code != 0 || got["holder"] != "seat-one" || got["id"] != nil {
			t.Fatalf("%s --holder: exit %d, sent %v, stderr=%q", verb[0], code, got, err)
		}
	}
}
