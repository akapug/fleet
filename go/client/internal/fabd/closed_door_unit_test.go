package fabd

import (
	"errors"
	"net"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestAClosedDoorOnThisMachineCostsNoUnitAndIsAskedLessAndLess(t *testing.T) {
	ln, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	_, port, _ := net.SplitHostPort(ln.Addr().String())
	number, _ := strconv.Atoi(port)
	d := newFakeDoor(t, map[string]any{"host": "127.0.0.1", "port": number})
	t.Setenv("FAKE_FABD", t.TempDir()+"/none")
	was := ending.Swap(false) // an earlier test may have ended this process's sharing
	masterUnitOff.Store(false)
	units := 0
	masterUnit = func() []string { units++; return nil }
	oldWait, oldRedial, oldDraw := restartWait, drainRedial, reconnectDraw
	t.Cleanup(func() {
		ending.Store(was)
		restartWait, drainRedial, reconnectDraw = oldWait, oldRedial, oldDraw
	})
	call := func() {
		t.Helper()
		_, err := Call(d.binding, proto.Request{Op: "job.submit"}, "", 0)
		var un *Unreachable
		if !errors.As(err, &un) || !un.Unsent || !un.Closed {
			t.Fatalf("a door with no fabd = %#v; want an unsent, closed Unreachable", err)
		}
	}

	restartWait = func(*Door) time.Duration { return 0 }
	call()
	if dials := len(d.lines(t, "dial")); units != 1 || dials != 1 {
		t.Fatalf("an open door: %d units, %d ssh; want one of each", units, dials)
	}
	ln.(*net.TCPListener).SetDeadline(time.Now().Add(50 * time.Millisecond))
	if conn, err := ln.Accept(); err == nil {
		conn.Close()
		t.Fatal("the door took a bare connection before ssh's own")
	}

	ln.Close()
	os.Remove(controlPath(d.binding.Gateway)) // the shared connection ended with its door
	var windows []time.Duration
	restartWait, drainRedial = func(*Door) time.Duration { return 400 * time.Millisecond }, 10*time.Millisecond
	reconnectDraw = func(window time.Duration) time.Duration {
		windows = append(windows, window)
		return window
	}
	call()
	if dials := len(d.lines(t, "dial")); units != 1 || dials != 1 {
		t.Fatalf("a closed door cost %d units and %d ssh", units-1, dials-1)
	}
	if len(windows) < 3 || len(windows) > 10 {
		t.Fatalf("a closed door was asked again after %v; want a few times, each later", windows)
	}
	for i := 1; i < len(windows); i++ {
		if windows[i] <= windows[i-1] {
			t.Fatalf("the waits between dials do not grow: %v", windows)
		}
	}
}

// Only a missing table means a machine with no IPv6. One that is there and was not read (out of files, a refused read) may
// name the listener, so the door is unknown and dialed, never taken for closed.
func TestATableNobodyCouldReadIsNoClosedDoor(t *testing.T) {
	was := procNet
	procNet = t.TempDir()
	t.Cleanup(func() { procNet = was })
	ask := func(what string, listens, known bool) {
		t.Helper()
		if l, k := ownListener("127.0.0.1", "8724"); l != listens || k != known {
			t.Errorf("%s: listens=%v known=%v, want %v %v", what, l, k, listens, known)
		}
	}
	ask("no table at all", false, false)
	if err := os.WriteFile(filepath.Join(procNet, "tcp"), []byte("  sl  local_address rem_address   st\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	ask("no IPv6, nothing listens", false, true)
	if err := os.Mkdir(filepath.Join(procNet, "tcp6"), 0o700); err != nil { // a read of it fails, and not as missing
		t.Fatal(err)
	}
	ask("an IPv6 table that was not read", false, false)
}
