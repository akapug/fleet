package main

// The routed store path took its bound from services.fleetd.timeout_ms (2000 ms) alone, while fleetd
// answers store.command at fleetd.handler_deadlines_s[store.command], else the route table's deadline_s,
// else fleetd.handler_timeout_s (30 s): the client gave up at 2 s with the call still running. A write
// then read "the write's outcome is unknown" (store.go), and a fence wait (store.lock_wait_ms, 30 s) or a
// backup could outlast any 2 s budget. The bound now comes from client.op_deadline_ms, floored at the
// handler deadline, the same resolution every other op takes (opdeadline.go).

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// storeBudgetTable routes one store read and one store write to the front, with the release's own
// read budget tiny, so only the op's deadline can carry the call past it.
func storeBudgetTable() map[string]any {
	table := testTable("new")
	table["routes"] = map[string]string{"fleet store list": "new", "fleet store add": "new"}
	table["domains"] = map[string]any{"store": map[string]any{"prefix": "fleet store", "writer": "new",
		"reads": []string{"fleet store list"}, "written_by": []string{"fleet store add"}}}
	service := table["services"].(map[string]any)["fleetd"].(map[string]any)
	service["timeout_ms"] = 60
	return table
}

// heldStoreFront answers hello, then holds each request for hold before answering it as the native store
// would (an answer object), counting the requests it took.
func heldStoreFront(t *testing.T, root string, hold time.Duration) (func() int, func()) {
	t.Helper()
	sockDir := filepath.Join(root, "_global", "fleetd-front", "run")
	if err := os.MkdirAll(sockDir, 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", filepath.Join(sockDir, "fleetd.sock"))
	if err != nil {
		t.Fatal(err)
	}
	var mu sync.Mutex
	taken := 0
	stop, done := make(chan struct{}), make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				c.SetDeadline(time.Now().Add(hold + 5*time.Second))
				var hello, req map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				if proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version,
					"min_proto": proto.Version, "max_proto": proto.Version,
					"domain_id": "held", "challenge": "held"}) != nil {
					return
				}
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				mu.Lock()
				taken++
				mu.Unlock()
				select {
				case <-time.After(hold):
					proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{
						"stdout": "held answer\n", "stderr": "", "rc": 0, "moved": true}})
				case <-stop:
				}
			}(conn)
		}
	}()
	return func() int { mu.Lock(); defer mu.Unlock(); return taken },
		func() { close(stop); ln.Close(); <-done }
}

// TestStoreBudgetCoversTheFrontsHandlerDeadline: the front holds store.command past the release's 60 ms
// read budget but well inside the 30 s the front may take; the client must still be waiting for it.
func TestStoreBudgetCoversTheFrontsHandlerDeadline(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, storeBudgetTable())
	home, err := os.MkdirTemp("/tmp", "sb")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	taken, stop := heldStoreFront(t, home, 400*time.Millisecond)
	defer stop()
	out, stderr, code := runEntry(t, home, filepath.Join(filepath.Dir(entry), "fleet"),
		[]string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}, "store", "list")
	if code != 0 || out != "held answer\n" {
		t.Fatalf("store list under a 400ms hold: code %d out %q stderr %q (requests %d); want the front's answer, not a 60 ms timeout",
			code, out, stderr, taken())
	}
}

// TestStoreWriteLostToTheBudgetIsAskedOnceMoreWithItsAttempt: a write the client stopped waiting for may
// still run in the front; the retry carries the same attempt id, so the front joins that run instead of
// writing twice (PROTOCOL.md "Attempts").
func TestStoreWriteLostToTheBudgetIsAskedOnceMoreWithItsAttempt(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, storeBudgetTable())
	home, err := os.MkdirTemp("/tmp", "sbw")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	sockDir := filepath.Join(home, "_global", "fleetd-front", "run")
	if err := os.MkdirAll(sockDir, 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", filepath.Join(sockDir, "fleetd.sock"))
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	var mu sync.Mutex
	var attempts []string
	stop, done := make(chan struct{}), make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				c.SetDeadline(time.Now().Add(5 * time.Second))
				var hello, req map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				if proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version,
					"min_proto": proto.Version, "max_proto": proto.Version,
					"domain_id": "held", "challenge": "held"}) != nil {
					return
				}
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				id, _ := req["attempt"].(string) // flat at the top level: a domain op's fields are the request's own
				mu.Lock()
				attempts = append(attempts, id)
				first := len(attempts) == 1
				mu.Unlock()
				if first {
					select { // the first try is never answered: the client's 60 ms budget runs out
					case <-time.After(2 * time.Second):
					case <-stop:
					}
					return
				}
				proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{
					"stdout": "written once\n", "stderr": "", "rc": 0, "moved": true}})
			}(conn)
		}
	}()
	defer func() { close(stop); ln.Close(); <-done }()
	out, stderr, code := runEntry(t, home, filepath.Join(filepath.Dir(entry), "fleet"),
		[]string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}, "store", "add", "prior", "an-entry", "| a statement | kw")
	if code != 0 {
		t.Fatalf("store add: code %d out %q stderr %q; want the retry's answer", code, out, stderr)
	}
	mu.Lock()
	defer mu.Unlock()
	if len(attempts) != 2 {
		t.Fatalf("the front took %d requests, want the first try and one retry", len(attempts))
	}
	if attempts[0] == "" || attempts[0] != attempts[1] {
		t.Fatalf("retry attempt %q != first %q (or empty): the front cannot join the run it started", attempts[1], attempts[0])
	}
}

func TestStoreNeverReachesAHomeTheCallerDidNotName(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, storeBudgetTable())
	fleet := filepath.Join(filepath.Dir(entry), "fleet")
	front := func(prefix string) (string, func() int) {
		home, err := os.MkdirTemp("/tmp", prefix)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.RemoveAll(home) })
		taken, stop := heldStoreFront(t, home, 0)
		t.Cleanup(stop)
		return home, taken
	}
	live, liveTaken := front("sl")
	toy, toyTaken := front("st")
	liveSock := "FLEETD_SOCK=" + filepath.Join(live, "_global", "fleetd-front", "run", "fleetd.sock")
	liveState := "FLEET_STATE_ROOT=" + filepath.Join(live, "_global", "fleetd-front")
	key := "FLEETD_KEY_FILE=" + writeSeatKey(t)
	add := []string{"store", "add", "prior", "an-entry", "| a statement | kw"}

	for _, c := range []struct {
		name, home string
		env        []string
	}{
		{"toy FLEET_HOME under the seat's socket", toy, []string{key, liveSock, liveState}},
		{"toy FLEET_STATE_ROOT under the seat's socket", live, []string{key, liveSock, "FLEET_STATE_ROOT=" + toy}},
	} {
		out, stderr, code := runEntry(t, c.home, fleet, c.env, add...)
		if code != 2 || !strings.Contains(stderr, "env -u FLEETD_SOCK -u FLEET_STATE_ROOT FLEET_HOME=TOY") {
			t.Fatalf("%s: code %d out %q stderr %q; want the refusal that names the way", c.name, code, out, stderr)
		}
		if liveTaken() != 0 || toyTaken() != 0 {
			t.Fatalf("%s: live took %d, toy took %d; want nothing sent", c.name, liveTaken(), toyTaken())
		}
	}
	if _, stderr, code := runEntry(t, toy, fleet, []string{key}, add...); code != 0 || toyTaken() != 1 || liveTaken() != 0 {
		t.Fatalf("toy home alone: code %d stderr %q live %d toy %d; want the write in the toy only", code, stderr, liveTaken(), toyTaken())
	}
	if _, stderr, code := runEntry(t, live, fleet, []string{key, liveSock, liveState}, add...); code != 0 || liveTaken() != 1 {
		t.Fatalf("a seat's own call: code %d stderr %q live %d; want it served as before", code, stderr, liveTaken())
	}
}
