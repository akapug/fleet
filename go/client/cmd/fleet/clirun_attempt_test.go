package main

import (
	"testing"
	"time"
)

func TestCliRunSendsAndReusesAttemptAcrossRetries(t *testing.T) {
	ok := map[string]any{"ok": true, "data": map[string]any{"lines": []string{"ok"}, "notes": []string{}, "rc": 0}}
	saturated := map[string]any{"ok": false, "error": "work_saturated", "detail": "busy"}
	path, requests := attemptFront(t, []map[string]any{saturated, ok, ok})
	key := writeSeatKey(t)

	ans, err := cliCallKey(path, []string{"seat", "mood", "set", "steady"}, false, nil, key, 5*time.Second)
	if err != nil || ans.RC != 0 {
		t.Fatalf("first cliCallKey: ans=%+v err=%v", ans, err)
	}
	first := <-requests
	second := <-requests
	id, _ := first["attempt"].(string)
	if len(id) != 32 {
		t.Fatalf("expected 32-hex attempt on cli.run, got %q", id)
	}
	for _, b := range []byte(id) {
		if !((b >= '0' && b <= '9') || (b >= 'a' && b <= 'f')) {
			t.Fatalf("attempt %q is not lowercase hex", id)
		}
	}
	if second["attempt"] != id {
		t.Fatalf("retry carried attempt %v, want same %q", second["attempt"], id)
	}

	if _, err := cliCallKey(path, []string{"seat", "mood", "set", "steady"}, false, nil, key, 5*time.Second); err != nil {
		t.Fatalf("second cliCallKey: %v", err)
	}
	next, _ := (<-requests)["attempt"].(string)
	if len(next) != 32 || next == id {
		t.Fatalf("second invocation must mint a distinct 32-hex attempt, got %q (prev %q)", next, id)
	}
}

func TestCliRunDropsAttemptForOlderFront(t *testing.T) {
	ok := map[string]any{"ok": true, "data": map[string]any{"lines": []string{"ok"}, "notes": []string{}, "rc": 0}}
	path, requests := attemptFront(t, []map[string]any{
		{"ok": false, "error": "unsupported_field"},
		ok,
	})
	key := writeSeatKey(t)

	ans, err := cliCallKey(path, []string{"seat", "mood", "set", "steady"}, false, nil, key, 5*time.Second)
	if err != nil || ans.RC != 0 {
		t.Fatalf("cliCallKey fallback: ans=%+v err=%v", ans, err)
	}
	first, second := <-requests, <-requests
	if first["attempt"] == nil || second["attempt"] != nil {
		t.Fatalf("first=%v second=%v: want attempt on first try then dropped on fallback", first["attempt"], second["attempt"])
	}
}
