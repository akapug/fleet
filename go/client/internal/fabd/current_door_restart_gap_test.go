package fabd

import (
	"context"
	"errors"
	"net"
	"os"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabdtest"
	"github.com/akapug/fleet/client/internal/proto"
)

// The kept client's route (cmd/fleet computeroute.go onboard, a plain Call of project.onboard) dialed in that
// window, never saw the stopping fabd's DRAINING refusal, and ocgo's `fab test` was refused outright: "no address
// of the gateway answered on port 8724... connection refused". Nothing was sent on such a dial, so it is dialed
// again up to client.door_restart_wait_s.

// hideSocket moves the fixture's socket path away, as a door between two fabds: a dial reads ENOENT until restore.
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

func TestCurrentBridgeExitAloneDoesNotProveTheDoorClosed(t *testing.T) {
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

func TestCurrentTimeoutAfterClosedDoorIsStillATimeout(t *testing.T) {
	shrinkDrain(t, 100*time.Millisecond)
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

func TestCurrentACallToAClosedDoorWaitsForTheNextFabdAndIsSentOnce(t *testing.T) {
	shrinkDrain(t, 5*time.Second)
	for _, op := range []string{"project.onboard", "job.submit"} {
		var sent atomic.Int32
		s := fabdtest.New(t, func(string, map[string]any) map[string]any {
			sent.Add(1)
			return okReply(map[string]any{"job": "job_next"})
		})
		time.AfterFunc(300*time.Millisecond, hideSocket(t, s.Socket))
		began := time.Now()
		reply, err := Call(testBinding(t, s), proto.Request{Op: op, Fields: map[string]any{"project": "p"}}, "", 0)
		if err != nil || Str(reply["job"]) != "job_next" || sent.Load() != 1 {
			t.Fatalf("%s through a closed door = %v, %v, sent %d; want the next fabd's answer, sent once", op, reply, err, sent.Load())
		}
		if took := time.Since(began); took < 250*time.Millisecond {
			t.Fatalf("%s answered after %s, before the door opened", op, took)
		}
	}
}

func TestCurrentASubmitToAClosedDoorPastItsWaitNamesTheWaitAndIsNotWaitedAgain(t *testing.T) {
	shrinkDrain(t, 400*time.Millisecond)
	var sent atomic.Int32
	s := fabdtest.New(t, func(string, map[string]any) map[string]any { sent.Add(1); return okReply(nil) })
	hideSocket(t, s.Socket)
	began := time.Now()
	_, err := CallRetrying(testBinding(t, s), proto.Request{Op: "job.submit"}, "k")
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
	if took < 400*time.Millisecond || took > 3*time.Second || sent.Load() != 0 {
		t.Fatalf("a closed door was waited %s and job.submit sent %d times; want the 400 ms wait once, nothing sent", took, sent.Load())
	}
}

func TestCurrentAClosedDoorWaitIsOffAtZero(t *testing.T) {
	shrinkDrain(t, 0)
	s := fabdtest.New(t, func(string, map[string]any) map[string]any { return okReply(nil) })
	hideSocket(t, s.Socket)
	began := time.Now()
	_, err := Call(testBinding(t, s), proto.Request{Op: "whoami"}, "", 0)
	var un *Unreachable
	if !errors.As(err, &un) || time.Since(began) > time.Second {
		t.Fatalf("door_restart_wait_s 0 = %v after %s; want the no-answer at once", err, time.Since(began))
	}
}

func TestCurrentEveryAddressRefusingIsAClosedDoor(t *testing.T) {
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

func TestCurrentCallHostsClosedRequiresEveryAddressClosed(t *testing.T) {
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
