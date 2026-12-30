package fabd

import (
	"context"
	"errors"
	"net"
	"os"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// A call with a limit of its own ends at its limit while fabd refuses the connection as full: the waits between
// the calls (client.submit_full_backoff_s doubled per try) are the caller's waits too.
func TestACallWithAEndedListensEndsAtItsLimitWhileFabdIsFull(t *testing.T) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond}))
	// The waits stay the real ones: a test that swapped fullSleep out would prove nothing about the wait that ran. The
	// server's refusals are what they are; the limit is what ends the call.
	ctx, cancel := context.WithTimeout(context.Background(), 50*time.Millisecond)
	defer cancel()
	dir, err := os.MkdirTemp("/tmp", "fab-fullctx-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	sock := dir + "/fabd.sock"
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			// Refuse the connection as full before any request frame, as server.py's _refuse_full does.
			_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"})
			c.Close()
		}
	}()
	tok := "tok"
	b := &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
	began := time.Now()
	_, err = CallRetryingContext(ctx, b, proto.Request{Op: "job.submit"}, "k")
	took := time.Since(began)
	ln.Close()
	<-done
	if !errors.Is(err, context.DeadlineExceeded) {
		t.Fatalf("a call whose ctx ended while fabd was full: err %v (%T); want context.DeadlineExceeded", err, err)
	}
	if took > time.Second {
		t.Fatalf("the call ran %s past its 50 ms limit; the waits between full refusals do not follow the ctx", took)
	}
	t.Logf("a call with a 50 ms limit against a full fabd ended in %s", took)
}
