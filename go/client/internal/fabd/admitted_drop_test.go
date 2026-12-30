package fabd

import (
	"context"
	"net"
	"os"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// A drop after a full refusal is one more try of the same request.
func TestADropAfterAFullRefusalIsAskedAgainWithTheSameRequest(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond}))
	saved := fullSleep
	fullSleep = func(context.Context, time.Duration) error { return nil }
	t.Cleanup(func() { fullSleep = saved })
	dir, err := os.MkdirTemp("/tmp", "fab-dropafterfull-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	ln, err := net.Listen("unix", dir+"/fabd.sock")
	if err != nil {
		t.Fatal(err)
	}
	keys := make(chan string, 8)
	go func() {
		// 1: full. 2 and 3: greeted, the request taken, dropped with no answer (one call's own two dials). 4: answered.
		for i := 1; ; i++ {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			if _, err := readDoc(c); err == nil {
				if i == 1 {
					_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"})
				} else {
					_ = proto.WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
					if doc, err := readDoc(c); err == nil {
						key, _ := doc["key"].(string)
						keys <- key
						if i > 3 {
							_ = proto.WriteFrame(c, map[string]any{"ok": true, "job": "job_a"})
						}
					}
				}
			}
			c.Close()
		}
	}()
	t.Cleanup(func() { ln.Close() })
	tok := "tok"
	reply, err := CallRetrying(&Binding{Socket: dir + "/fabd.sock", Token: &tok, Project: "p", Repo: "r"},
		proto.Request{Op: "job.submit", Fields: map[string]any{"key": "k"}}, "k")
	if err != nil || reply["job"] != "job_a" {
		t.Fatalf("reply %v, err %v; want the fourth dial's answer", reply, err)
	}
	if len(keys) != 3 {
		t.Fatalf("fabd took the request %d times, want 3", len(keys))
	}
	for range 3 {
		if key := <-keys; key != "k" {
			t.Fatalf("a dial carried key %q, want the same one", key)
		}
	}
}
