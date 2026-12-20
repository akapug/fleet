package fabd

import (
	"errors"
	"net"
	"os"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// A caller trusting that would submit the job again. Once any dial of a call went out, the call may have reached a
// fabd, whatever its later dials say of themselves.
func TestACallSentOnceThenFindingTheDoorClosedNeverSaysItWasNotSent(t *testing.T) {
	shrinkDrain(t, 200*time.Millisecond)
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond}))
	for _, tc := range []struct {
		op   string
		call func(*Binding, proto.Request) error
	}{
		{"job.submit", func(b *Binding, r proto.Request) error { _, err := CallRetrying(b, r, "k"); return err }},
		{"node.gc", func(b *Binding, r proto.Request) error { _, err := Call(b, r, "", 0); return err }}, // ResendSafe: resending
	} {
		dir, err := os.MkdirTemp("/tmp", "fab-sentonce-")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.RemoveAll(dir) })
		sock := dir + "/fabd.sock"
		ln, err := net.Listen("unix", sock)
		if err != nil {
			t.Fatal(err)
		}
		var sent atomic.Int32
		go func() { // one fabd that takes the request and stops before it answers, leaving the door closed
			c, err := ln.Accept()
			if err != nil {
				return
			}
			defer c.Close()
			if _, err := readDoc(c); err != nil {
				return
			}
			_ = proto.WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
			if _, err := readDoc(c); err == nil {
				sent.Add(1)
			}
			ln.Close() // removes the socket path: the next dial reads ENOENT, a closed door
		}()
		tok := "tok"
		b := &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
		err = tc.call(b, proto.Request{Op: tc.op})
		var un *Unreachable
		if !errors.As(err, &un) {
			t.Fatalf("%s: got %#v; want an Unreachable", tc.op, err)
		}
		if sent.Load() != 1 {
			t.Fatalf("%s reached fabd %d times; want once", tc.op, sent.Load())
		}
		if un.Unsent || strings.Contains(un.Msg, "never sent") || strings.Contains(un.Msg, "nothing was sent") {
			t.Fatalf("%s went out once, yet the call reads unsent: %#v", tc.op, un)
		}
		if !strings.Contains(un.Msg, "may have reached a fabd") {
			t.Fatalf("%s: message %q does not say the earlier dial may have reached a fabd", tc.op, un.Msg)
		}
		t.Logf("%s: %s", tc.op, un.Msg)
		if tc.op == "job.submit" && !strings.Contains(un.Msg, "retry with --key k") {
			t.Fatalf("%s: message %q lost the --key hint", tc.op, un.Msg)
		}
	}
}
