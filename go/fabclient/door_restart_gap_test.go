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

// 12-14 19:48:50Z: a release flip restarted the door's fabd, and for the ~6 s between the old fabd's exit (its gateway
// sshd dies with it) and the new one's gateway sshd, every address of the door refused the connection. A client that
// dialed in that window never saw the stopping fabd's DRAINING refusal, so throughDrain's redial never armed: ocgo's
// `fab test` was refused outright ("no address of the gateway answered on port 8724 ... connection refused"). Nothing was
// sent on such a dial, so it is dialed again until a fabd answers, up to client.door_restart_wait_s.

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

func TestGen5BridgeExitAloneDoesNotProveTheDoorClosed(t *testing.T) {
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

func TestGen5TimeoutAfterClosedDoorIsStillATimeout(t *testing.T) {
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
