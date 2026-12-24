package fabd

import (
	"net"
	"os"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// A full fabd is asked again, whatever the op.
func TestAFullFabdIsAskedAgainAlsoAfterADrop(t *testing.T) {
	t.Cleanup(func(d []time.Duration) func() { return func() { retryDelays = d } }(retryDelays))
	retryDelays = []time.Duration{time.Millisecond}
	saved := fullSleep
	fullSleep = func(time.Duration) {}
	t.Cleanup(func() { fullSleep = saved })
	for op, drops := range map[string]int{"job.submit": 2, "job.get": 0} {
		dir, err := os.MkdirTemp("/tmp", "fab-full-")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.RemoveAll(dir) })
		ln, err := net.Listen("unix", dir+"/s")
		if err != nil {
			t.Fatal(err)
		}
		took := make(chan any, 16)
		go func() {
			for i := 0; ; i++ {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				var doc map[string]any
				if proto.ReadFrame(c, &doc) == nil {
					if i == 0 {
						proto.WriteFrame(c, map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"})
					} else {
						proto.WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fabd"})
						if proto.ReadFrame(c, &doc) == nil {
							took <- doc["key"]
							if i > drops {
								proto.WriteFrame(c, map[string]any{"ok": true, "job": "job_a"})
							}
						}
					}
				}
				c.Close()
			}
		}()
		tok := "tok"
		b := &Binding{Socket: dir + "/s", Token: &tok, Project: "p", Repo: "r"}
		request := proto.Request{Op: op, Fields: map[string]any{"key": "k"}}
		var reply map[string]any
		if op == "job.submit" {
			reply, err = CallRetrying(b, request, "k")
		} else {
			reply, err = Call(b, request, "", 5*time.Second)
		}
		ln.Close()
		if err != nil || reply["job"] != "job_a" || len(took) != drops+1 {
			t.Fatalf("%s: reply %v, err %v, %d requests taken; want the last dial's answer after %d drops", op, reply, err, len(took), drops)
		}
		for range drops + 1 {
			if key := <-took; key != "k" {
				t.Fatalf("%s: a dial carried key %v, want the same one", op, key)
			}
		}
	}
}
