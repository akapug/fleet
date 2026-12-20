package main

import (
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// The no_reader text the client says for its own fd 1 named a Claude Code Monitor for every --follow. It now
// reports why to fleetd as the client fact no_reader and says fleetd's refusal, which names the seat's own
// beacons.arm_recipes recipe; a fleetd that cannot answer leaves a sentence naming no harness's arm.
func TestChatNoReaderNamesTheSeatsOwnRecipe(t *testing.T) {
	const why = "its stdout is a pipe whose reader has gone"
	for _, tc := range []struct{ seat, arm string }{
		{"agy-ex", "Bash(command: \"fleet chat wait --seat agy-ex\", run_in_background: true)"},
		{"claude-ex", "Monitor(command: \"fleet chat wait --seat claude-ex --replace --follow\", description: \"inbox beacon\", timeout_ms: 1800000)"},
	} {
		key, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
			client, _ := fields["client"].(map[string]any)
			if op != "chat.wait" || client["no_reader"] != why {
				return proto.Response{OK: true}
			}
			return proto.Response{Error: "no_reader", Detail: "fleet chat wait for " + tc.seat + ": nothing reads this wait's output (" + why + "): " + tc.arm}
		})
		resp, err := callOp(sock, key, 5*time.Second, chatNoReaderRequest(why, true, "s-1"))
		got := chatNoReaderText(tc.seat, why, resp, err)
		if !strings.HasSuffix(got, tc.arm) {
			t.Fatalf("%s: the no_reader text names another arm than the seat's own %q: %s", tc.seat, tc.arm, got)
		}
		if tc.seat == "agy-ex" && (strings.Contains(got, "Monitor(") || strings.Contains(got, "--follow")) {
			t.Fatalf("an agy seat is told a Claude Code Monitor: %s", got)
		}
		reqs := seen()
		if len(reqs) != 1 {
			t.Fatalf("%s: one call, got %v", tc.seat, reqs)
		}
		fields, _ := reqs[0]["fields"].(map[string]any)
		if hold, _ := fields["hold_ms"].(float64); hold != 1 || fields["follow"] != true || fields["session"] != "s-1" {
			t.Fatalf("%s: the call is a 1 ms hold of the same wait: %v", tc.seat, fields)
		}
	}
	for _, unread := range []proto.Response{{OK: true}, {Error: "unknown_op", Detail: "x"}} {
		got := chatNoReaderText("agy-ex", why, unread, nil)
		if strings.Contains(got, "Monitor(") || strings.Contains(got, "--follow") || !strings.Contains(got, "fleet seat boot-brief") {
			t.Fatalf("with no fleetd answer the text names a harness's arm, not the boot brief's: %s", got)
		}
	}
}
