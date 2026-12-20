package main

import (
	"testing"
	"time"
)

func TestReleaseIsAskedOfTheFrontViaCliRun(t *testing.T) {
	answer := map[string]any{"ok": true, "data": map[string]any{"lines": []string{"channel=staging current=<none> front=<none>"}, "notes": []string{}, "rc": 0}}
	path, requests := attemptFront(t, []map[string]any{answer})
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	handler := routeHandlers["fab release"]
	if handler == nil {
		t.Fatal("fab release has no handler, so fabc-client runs Python releaseverb.py")
	}
	out := handler([]string{"door", "status", "--channel", "staging"}, routeCall{socket: path, timeout: 5 * time.Second, verb: "fab release"})
	if !out.served || out.exit != 0 || out.miss != nil {
		t.Fatalf("release was not served: %+v", out)
	}
	req := <-requests
	words, _ := req["words"].([]any)
	if req["op"] != "cli.run" || len(words) != 5 || words[0] != "release" || words[1] != "door" || words[2] != "status" || words[3] != "--channel" || words[4] != "staging" {
		t.Fatalf("the front was asked %v", req)
	}
	for _, verb := range []string{"fab release nightly status", "fab release nightly run", "fab release nightly --install-timer"} {
		if routeHandlers[verb] == nil {
			t.Fatalf("%s has no handler", verb)
		}
	}
}
