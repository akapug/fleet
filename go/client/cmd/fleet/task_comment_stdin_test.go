package main

import (
	"os"
	"testing"
	"time"
)

func TestTaskCommentStdinSendsTheTextWhole(t *testing.T) {
	home := t.TempDir()
	socket, captured, stop := fakeFleetdAuth(t, home)
	defer stop()
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	const body = "it's (a) comment with both breakers"
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	if _, err := w.WriteString(body); err != nil {
		t.Fatal(err)
	}
	w.Close()
	old := os.Stdin
	os.Stdin = r
	defer func() { os.Stdin = old }()
	got := serveTaskRead("comment")([]string{"task/24953", "--stdin"}, routeCall{socket: socket, timeout: 5 * time.Second})
	if !got.served || got.miss != nil {
		t.Fatalf("comment --stdin was not served: %+v", got)
	}
	_, request := captured.snapshot()
	if request["op"] != "task.comment" {
		t.Fatalf("wrong operation: %v", request)
	}
	sent, ok := request["args"].([]any)
	if !ok || len(sent) != 2 || sent[0] != "task/24953" || sent[1] != body {
		t.Fatalf("the stdin text did not arrive whole: %v", request["args"])
	}
}
