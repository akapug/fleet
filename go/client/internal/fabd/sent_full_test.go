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

// The same lost-earlier-dial shape one loop out: CallRetrying asks callAnswered again after fabd refuses the connection as
// full, and each callAnswered started with no memory of the dials before it. A submit whose first dial went out and got
// no answer, whose next dial was refused as full, and whose next attempt found the door closed read "job.submit was never
// sent", though the first dial may have reached a fabd.
func TestACallSentOnceThenRefusedFullThenFindingTheDoorClosedNeverSaysItWasNotSent(t *testing.T) {
	shrinkDrain(t, 200*time.Millisecond)
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond}))
	oldFull := fullSleep
	fullSleep = func(time.Duration) {}
	t.Cleanup(func() { fullSleep = oldFull })
	for _, op := range []string{"job.submit", "source.check"} {
		dir, err := os.MkdirTemp("/tmp", "fab-sentfull-")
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
		go func() {
			defer ln.Close()      // removes the socket path: every later dial reads ENOENT, a closed door
			c, err := ln.Accept() // the first fabd takes the request and never answers
			if err != nil {
				return
			}
			if _, err := readDoc(c); err == nil {
				_ = proto.WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
				if _, err := readDoc(c); err == nil {
					sent.Add(1)
				}
			}
			c.Close()
			c, err = ln.Accept() // the next refuses the connection as full, before any request
			if err != nil {
				return
			}
			if _, err := readDoc(c); err == nil {
				_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"})
			}
			c.Close()
		}()
		tok := "tok"
		b := &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
		_, err = CallRetrying(b, proto.Request{Op: op}, "k")
		var un *Unreachable
		if !errors.As(err, &un) {
			t.Fatalf("%s: got %#v; want an Unreachable", op, err)
		}
		if sent.Load() != 1 {
			t.Fatalf("%s reached fabd %d times; want once", op, sent.Load())
		}
		t.Logf("%s: %s", op, un.Msg)
		if un.Unsent || strings.Contains(un.Msg, "never sent") || strings.Contains(un.Msg, "nothing was sent") {
			t.Fatalf("%s went out once, yet the call reads unsent: %#v", op, un)
		}
		if !strings.Contains(un.Msg, "may have reached a fabd") || !strings.Contains(un.Msg, "retry with --key k") {
			t.Fatalf("%s: message %q does not say the earlier dial may have reached a fabd, with the --key hint", op, un.Msg)
		}
	}
}

// CallRetrying's full refusals running out: once a dial of the call went out and got no answer, the call may have
// reached a fabd, so it ends UNKNOWN with the --key hint, never a plain full refusal a caller reads as not
// admitted and submits again. With no dial out, the full refusal stands: fabd refused before dispatch, nothing
// admitted.
func TestFullRefusalsRunningOutAfterADialWentOutReadUnknown(t *testing.T) {
	sent, full, err := callRetryingIntoFull(t, true)
	var un *Unreachable
	if !errors.As(err, &un) || connectionsFull(err) != nil {
		t.Fatalf("got %#v; want an Unreachable, not the full refusal", err)
	}
	if want := int32(doorSetting(nil, "submit_full_attempts") + 1); sent != 1 || full != want {
		t.Fatalf("fabd took the request %d times and refused %d connections as full; want 1 and %d", sent, full, want)
	}
	t.Logf("job.submit: %s", un.Msg)
	if un.Unsent || strings.Contains(un.Msg, "never sent") || strings.Contains(un.Msg, "nothing was sent") {
		t.Fatalf("job.submit went out once, yet the call reads unsent: %#v", un)
	}
	for _, say := range []string{"refused the connection as full (stream.max_connections)", "may have reached a fabd", "outcome UNKNOWN, retry with --key k"} {
		if !strings.Contains(un.Msg, say) {
			t.Fatalf("message %q does not say %q", un.Msg, say)
		}
	}
}

func TestFullRefusalsRunningOutBeforeAnyDialWentOutReadFull(t *testing.T) {
	sent, full, err := callRetryingIntoFull(t, false)
	var un *Unreachable
	if connectionsFull(err) == nil || errors.As(err, &un) {
		t.Fatalf("got %#v; want the full refusal", err)
	}
	if want := int32(doorSetting(nil, "submit_full_attempts") + 1); sent != 0 || full != want {
		t.Fatalf("fabd took the request %d times and refused %d connections as full; want 0 and %d", sent, full, want)
	}
}

// callRetryingIntoFull runs a job.submit through CallRetrying against a fake fabd that refuses every connection as full,
// after, when takeFirst, a first one that takes the request and closes without an answer.
func callRetryingIntoFull(t *testing.T, takeFirst bool) (sent, full int32, err error) {
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond}))
	oldFull := fullSleep
	fullSleep = func(time.Duration) {}
	t.Cleanup(func() { fullSleep = oldFull })
	dir, err := os.MkdirTemp("/tmp", "fab-fullrunout-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	ln, err := net.Listen("unix", dir+"/fabd.sock")
	if err != nil {
		t.Fatal(err)
	}
	var took, refused atomic.Int32
	done := make(chan struct{})
	go func() {
		defer close(done)
		for first := takeFirst; ; first = false {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			if _, err := readDoc(c); err == nil {
				if first {
					_ = proto.WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
					if _, err := readDoc(c); err == nil {
						took.Add(1)
					}
				} else {
					refused.Add(1)
					_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"})
				}
			}
			c.Close()
		}
	}()
	tok := "tok"
	_, err = CallRetrying(&Binding{Socket: dir + "/fabd.sock", Token: &tok, Project: "p", Repo: "r"}, proto.Request{Op: "job.submit"}, "k")
	ln.Close()
	<-done
	return took.Load(), refused.Load(), err
}
