package fabclient

import (
	"context"
	"errors"
	"net"
	"os"
	"strings"
	"sync/atomic"
	"testing"
	"time"
)

// A client that dialed in that window never saw the stopping fabd's DRAINING refusal, so throughDrain's redial
// never armed: ocgo's `fab test` was refused outright ("no address of the gateway answered on port 8724...
// connection refused"). Nothing was sent on such a dial, so it is dialed again until a fabd answers, up to
// client.door_restart_wait_s.

// hideSocket moves a unix socket's path away, as a door between two fabds: a dial reads ENOENT until restore puts it back.
func hideSocket(t *testing.T, sock string) (restore func()) {
	t.Helper()
	if err := os.Rename(sock, sock+".gone"); err != nil {
		t.Fatal(err)
	}
	return func() {
		if err := os.Rename(sock+".gone", sock); err != nil {
			t.Error(err)
		}
	}
}

func shrinkRestartWait(t *testing.T, d time.Duration) {
	t.Helper()
	oldWait, oldRedial := restartWait, drainRedial
	restartWait, drainRedial = func(*Door) time.Duration { return d }, 20*time.Millisecond
	t.Cleanup(func() { restartWait, drainRedial = oldWait, oldRedial })
}

func TestBridgeExitAloneDoesNotProveTheDoorClosed(t *testing.T) {
	d := newFakeDoor(t, map[string]any{"ssh_persist_s": 0})
	sshPath = t.TempDir() + "/bridge"
	if err := os.WriteFile(sshPath, []byte("#!/bin/sh\nprintf '%s\\n' \"$BRIDGE_ERROR\" >&2\nexit 75\n"), 0o700); err != nil {
		t.Fatal(err)
	}
	for msg, closed := range map[string]bool{
		"fabd is not answering: Connection refused (os error 111)":              true,
		"fabd is not answering: [Errno 2] No such file or directory":            true,
		"fabd is not answering: Connection timed out (os error 110)":            false,
		"fabd handshake failed: Resource temporarily unavailable (os error 11)": false,
		"": false, // pump failure
	} {
		t.Setenv("BRIDGE_ERROR", msg)
		_, err := openCall(context.Background(), d.binding, "project.onboard", time.Second)
		var un *Unreachable
		if !errors.As(err, &un) || !un.Unsent || un.Closed != closed {
			t.Errorf("bridge 75 %q: got %#v, want unsent, closed=%v", msg, err, closed)
		}
	}
}

func TestTimeoutAfterClosedDoorIsStillATimeout(t *testing.T) {
	shrinkRestartWait(t, 100*time.Millisecond)
	timeout := &Unreachable{Unsent: true, Msg: "no TCP answer within 1s"}
	calls := 0
	_, err := throughDrain(context.Background(), nil, "job.submit", func() (int, error) {
		calls++
		if calls == 1 {
			return 0, &Unreachable{Unsent: true, Closed: true}
		}
		return 0, timeout
	})
	if err != timeout || calls != 2 {
		t.Fatalf("timeout after refusal: got %#v after %d dials, want original timeout on second dial", err, calls)
	}
}

func TestACallToAClosedDoorWaitsForTheNextFabdAndIsSentOnce(t *testing.T) {
	shrinkRestartWait(t, 5*time.Second)
	for _, op := range []string{"project.onboard", "job.submit"} {
		var sent atomic.Int32
		b := fakeFabd(t, func(req map[string]any) (map[string]any, []byte) {
			sent.Add(1)
			return map[string]any{"ok": true, "job": "job_next"}, nil
		})
		restore := hideSocket(t, b.Socket)
		time.AfterFunc(300*time.Millisecond, restore)
		began := time.Now()
		reply, err := Call(b, Request{Op: op, Fields: map[string]any{"project": "p"}}, "", 0)
		if err != nil || Str(reply["job"]) != "job_next" {
			t.Fatalf("%s through a closed door = %v, %v; want the next fabd's answer", op, reply, err)
		}
		if sent.Load() != 1 {
			t.Fatalf("%s reached fabd %d times; want once", op, sent.Load())
		}
		if took := time.Since(began); took < 250*time.Millisecond {
			t.Fatalf("%s answered after %s, before the door opened", op, took)
		}
	}
}

func TestASubmitToAClosedDoorPastItsWaitIsUnsentAndNamesTheWait(t *testing.T) {
	shrinkRestartWait(t, 400*time.Millisecond)
	var sent atomic.Int32
	b := fakeFabd(t, func(map[string]any) (map[string]any, []byte) { sent.Add(1); return map[string]any{"ok": true}, nil })
	hideSocket(t, b.Socket)
	began := time.Now()
	_, err := CallRetrying(b, Request{Op: "job.submit"}, "k")
	took := time.Since(began)
	var un *Unreachable
	if !errors.As(err, &un) || !un.Closed {
		t.Fatalf("a door that stays closed = %#v; want a closed Unreachable", err)
	}
	for _, want := range []string{"client.door_restart_wait_s", "job.submit was never sent", "retry with --key k"} {
		if !strings.Contains(un.Msg, want) {
			t.Fatalf("message %q does not name %q", un.Msg, want)
		}
	}
	if took < 400*time.Millisecond || took > 3*time.Second {
		t.Fatalf("a closed door was waited %s; want the 400 ms wait once, not again on each of CallRetrying's tries", took)
	}
	if sent.Load() != 0 {
		t.Fatalf("job.submit reached fabd %d times through a closed door", sent.Load())
	}
}

// A refusal that is not a closed door (a hello refused for a reason) stays an answer: no wait.
func TestAClosedDoorWaitIsOffAtZero(t *testing.T) {
	shrinkRestartWait(t, 0)
	b := fakeFabd(t, func(map[string]any) (map[string]any, []byte) { return map[string]any{"ok": true}, nil })
	hideSocket(t, b.Socket)
	began := time.Now()
	_, err := Call(b, Request{Op: "whoami"}, "", 0)
	var un *Unreachable
	if !errors.As(err, &un) || time.Since(began) > time.Second {
		t.Fatalf("door_restart_wait_s 0 = %v after %s; want the no-answer at once", err, time.Since(began))
	}
}

// The door as the hub runs it: ssh to the gateway port, which says "Connection refused" (rc 255) while no fabd's gateway
// sshd listens there. The door's own door_restart_wait_s bounds the wait.
func TestAGatewayCallThroughARefusedDoorWaitsForTheNextFabd(t *testing.T) {
	d := newFakeDoor(t, map[string]any{"ssh_persist_s": 0, "door_restart_wait_s": 5})
	oldRedial := drainRedial
	drainRedial = 50 * time.Millisecond
	t.Cleanup(func() { drainRedial = oldRedial })
	var sent atomic.Int32
	fabd := fakeFabd(t, func(map[string]any) (map[string]any, []byte) {
		sent.Add(1)
		return map[string]any{"ok": true, "name": "next"}, nil
	})
	t.Setenv("FAKE_FABD", fabd.Socket)
	restore := hideSocket(t, fabd.Socket)
	time.AfterFunc(500*time.Millisecond, restore)
	reply, err := Call(d.binding, Request{Op: "project.onboard"}, "", 0)
	if err != nil || Str(reply["name"]) != "next" || sent.Load() != 1 {
		t.Fatalf("a call through a refused door = %v, %v, sent %d; want the next fabd's answer, sent once", reply, err, sent.Load())
	}
	if dials := len(d.lines(t, "dial")); dials < 2 {
		t.Fatalf("%d ssh dials; want the refused one and the one that answered", dials)
	}
}

// Every address of a multi-address door refusing the connection is a closed door; one that does not answer in time is not.
func TestEveryAddressRefusingIsAClosedDoor(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	_, port, _ := net.SplitHostPort(ln.Addr().String())
	ln.Close() // nothing listens there now: connection refused
	door := &Door{Hosts: []string{"127.0.0.1", "localhost"}, Port: port, DoorProbeS: 1}
	_, err = pickHost(door, nil)
	var un *Unreachable
	if !errors.As(err, &un) || !un.Unsent || !un.Closed {
		t.Fatalf("every address refusing = %#v; want an unsent, closed Unreachable", err)
	}
	_, err = pickHost(door, []lostHost{{host: "127.0.0.1", why: "no TCP answer within 1s"}})
	if !errors.As(err, &un) || un.Closed {
		t.Fatalf("an address that timed out = %#v; want an Unreachable that is not a closed door", err)
	}
}

// A silent master saw no hello. Only the fresh dial knows whether the write went out.
func TestSilentMasterFreshDialAcrossRestart(t *testing.T) {
	oldSSH, oldProbe, oldRedial := sshPath, probeHost, drainRedial
	t.Cleanup(func() { sshPath, probeHost, drainRedial = oldSSH, oldProbe, oldRedial })
	sshPath, drainRedial = "/bin/true", time.Millisecond
	probeHost = func(host, _ string, _ time.Duration) string {
		if host == "alternate" {
			return "dial tcp alternate:8724: connect: connection refused"
		}
		return ""
	}
	b := &Binding{Gateway: &Door{Hosts: []string{"primary", "alternate"}, Port: "8724"}}
	if got, want := restartWait(b.Gateway), time.Duration(shipped["door_restart_wait_s"])*time.Second; got != want || want <= 0 {
		t.Fatalf("restart wait of a door that names none = %s; want the shipped %s", got, want)
	}
	for _, unsent := range []bool{true, false} {
		dials, writes := 0, 0
		_, err := throughDrain(context.Background(), b.Gateway, "project.onboard", func() (int, error) {
			return routeCall(b, "project.onboard", func(one *Binding) (int, error) {
				dials++
				switch dials {
				case 1:
					return 0, &silentMaster{path: t.TempDir() + "/master"}
				case 2:
					if !one.Gateway.NoMux {
						t.Fatal("expected a fresh dial")
					}
					if unsent {
						return 0, &Unreachable{Msg: "connection refused", Unsent: true, Closed: true}
					}
					writes++
					return 0, &Unreachable{Msg: "lost reply"}
				}
				writes++
				return 1, nil
			})
		})
		if (err == nil) != unsent || writes != 1 {
			t.Errorf("unsent=%v: %d dials, %d writes, err=%v; want one write and recovery only before send", unsent, dials, writes, err)
		}
	}
}

func TestCallHostsClosedRequiresEveryAddressClosed(t *testing.T) {
	saved := probeHost
	t.Cleanup(func() { probeHost = saved })
	probeHost = func(host, _ string, _ time.Duration) string {
		if host == "127.0.0.1" {
			return ""
		}
		return "dial tcp localhost:8724: connect: connection refused"
	}
	door := &Door{Hosts: []string{"127.0.0.1", "localhost"}, Port: "8724", DoorProbeS: 1}
	_, err := callHosts(&Binding{Gateway: door}, func(one *Binding) (map[string]any, error) {
		return nil, &Unreachable{Msg: "project.onboard: bridge exit 75", Unsent: true, Closed: true}
	})
	var un *Unreachable
	if !errors.As(err, &un) || !un.Unsent || !un.Closed {
		t.Fatalf("closed dial + refused probe = %#v; want unsent closed Unreachable", err)
	}
	_, err = callHosts(&Binding{Gateway: door}, func(one *Binding) (map[string]any, error) {
		return nil, &Unreachable{Msg: "project.onboard: banner", Unsent: true, Closed: false}
	})
	if !errors.As(err, &un) || !un.Unsent || un.Closed {
		t.Fatalf("non-closed dial + refused probe = %#v; want unsent non-closed Unreachable", err)
	}
}

// A caller trusting that would submit the job again. Once any dial of a call went out, the call may have reached a
// fabd, whatever its later dials say of themselves.
func TestACallSentOnceThenFindingTheDoorClosedNeverSaysItWasNotSent(t *testing.T) {
	shrinkRestartWait(t, 200*time.Millisecond)
	t.Cleanup(SetRetryDelays([]time.Duration{time.Millisecond}))
	for _, tc := range []struct {
		op   string
		call func(*Binding, Request) error
	}{
		{"job.submit", func(b *Binding, r Request) error { _, err := CallRetrying(b, r, "k"); return err }},
		{"node.gc", func(b *Binding, r Request) error { _, err := Call(b, r, "", 0); return err }}, // ResendSafe: resending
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
			_ = WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
			if _, err := readDoc(c); err == nil {
				sent.Add(1)
			}
			ln.Close() // removes the socket path: the next dial reads ENOENT, a closed door
		}()
		tok := "tok"
		b := &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
		err = tc.call(b, Request{Op: tc.op})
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

// The same lost-earlier-dial shape one loop out: CallRetrying asks callAnswered again after fabd refuses the connection as
// full, and each callAnswered started with no memory of the dials before it. A submit whose first dial went out and got
// no answer, whose next dial was refused as full, and whose next attempt found the door closed read "job.submit was never
// sent", though the first dial may have reached a fabd.
func TestACallSentOnceThenRefusedFullThenFindingTheDoorClosedNeverSaysItWasNotSent(t *testing.T) {
	shrinkRestartWait(t, 200*time.Millisecond)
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
				_ = WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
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
				_ = WriteFrame(c, map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"})
			}
			c.Close()
		}()
		tok := "tok"
		b := &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
		_, err = CallRetrying(b, Request{Op: op}, "k")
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
					_ = WriteFrame(c, map[string]any{"ok": true, "proto": 1, "server": "fake-fabd"})
					if _, err := readDoc(c); err == nil {
						took.Add(1)
					}
				} else {
					refused.Add(1)
					_ = WriteFrame(c, map[string]any{"ok": false, "error": "BACKPRESSURE", "detail": "stream.max_connections"})
				}
			}
			c.Close()
		}
	}()
	tok := "tok"
	_, err = CallRetrying(&Binding{Socket: dir + "/fabd.sock", Token: &tok, Project: "p", Repo: "r"}, Request{Op: "job.submit"}, "k")
	ln.Close()
	<-done
	return took.Load(), refused.Load(), err
}
