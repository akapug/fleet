package main

import (
	"testing"
	"time"
)

func TestPeekIsAskedOfTheFrontWithItsWordsAndCwd(t *testing.T) {
	answer := map[string]any{"ok": true, "data": map[string]any{"stdout": "", "stderr": "", "exit": 0}}
	path, requests := attemptFront(t, []map[string]any{answer})
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	handler := routeHandlers["fab work peek"]
	if handler == nil {
		t.Fatal("fab work peek has no handler, so the release script runs it")
	}
	out := handler([]string{"--drop", "HEAD", "--seat", "fixture"}, routeCall{socket: path, timeout: 5 * time.Second, verb: "fab work peek"})
	if !out.served || out.exit != 0 || out.miss != nil {
		t.Fatalf("the peek was not served: %+v", out)
	}
	req := <-requests
	args, _ := req["args"].([]any)
	if req["op"] != "work.peek" || len(args) != 4 || args[0] != "--drop" || args[3] != "fixture" {
		t.Fatalf("the front was asked %v", req)
	}
	if cwd, _ := req["cwd"].(string); cwd == "" || cwd[0] != '/' {
		t.Fatalf("the peek carried cwd %v", req["cwd"])
	}
}
