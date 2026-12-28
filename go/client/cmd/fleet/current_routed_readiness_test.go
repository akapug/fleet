package main

import (
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestCurrentRoutedReadiness(t *testing.T) {
	for _, tc := range []struct {
		name                     string
		bound                    int
		read                     bool
		launch                   string
		steps                    []string
		code, connects, requests int
		stderr                   string
		minTime, maxTime         time.Duration
		stopped                  bool // on purpose, a moment ago; its next start is 300 ms away
	}{
		{name: "down refused", bound: 2000, code: 2, stderr: "fleet's server does not run", maxTime: 5 * time.Second},
		{name: "stopped on purpose, then started", stopped: true, bound: 5000, steps: []string{"ok"}, connects: 1, requests: 1,
			stderr: "stopped on purpose a moment ago", minTime: 250 * time.Millisecond},
		{name: "start then one write", bound: 1500, steps: []string{"reset", "reset", "ok", "ok"}, connects: 4, requests: 1, minTime: 80 * time.Millisecond},
		{name: "launch prepares once", launch: "launch", bound: 1500, steps: []string{"reset", "ok", "ok"}, connects: 3, requests: 1},
		{name: "seat launch prepares once", launch: "seat launch", bound: 1500, steps: []string{"reset", "ok", "ok"}, connects: 3, requests: 1},
		{name: "never ready", bound: 220, steps: []string{"reset"}, code: 2, connects: 4,
			stderr: "did not read ready within 220ms", minTime: 190 * time.Millisecond, maxTime: 5 * time.Second},
		{name: "probe spends only remaining deadline", bound: 35, steps: []string{"reset", "stall"}, code: 2, connects: 2,
			stderr: "did not read ready within 35ms", minTime: 25 * time.Millisecond, maxTime: 5 * time.Second},
		{name: "zero budget never probes", steps: []string{"reset", "ok"}, code: 2, connects: 1,
			stderr: "did not read ready within 0s"},
		{name: "lost write reply stays unknown", bound: 1500, steps: []string{"drop", "ok"}, code: 2, connects: 1, requests: 1,
			stderr: "outcome is unknown"},
		{name: "lost write reply after readiness stays unknown", bound: 1500, steps: []string{"reset", "ok", "drop", "ok"},
			code: 2, connects: 3, requests: 1, stderr: "outcome is unknown"},
		{name: "idempotent read still retries", read: true, bound: 1500, steps: []string{"drop", "ok"}, connects: 2, requests: 2},
		{name: "read uses only one retry", read: true, bound: 1500, steps: []string{"reset", "ok", "drop", "ok"}, connects: 3,
			requests: 1, code: 2, stderr: "retried once after the front read ready"},
		{name: "failure after earlier sent request is not pre-request", bound: 1500,
			steps: []string{"unsupported", "reset", "ok", "ok"}, code: 2, connects: 2, requests: 1, stderr: "hello read"},
	} {
		t.Run(tc.name, func(t *testing.T) {
			table := testTable("new")
			verb := "fleet utilization"
			args := []string{"utilization", "run", "--timeout", "200"}
			if tc.launch != "" {
				verb = "fleet " + tc.launch
				args = []string{"seat", "launch", "sample"}
				if tc.launch == "launch" {
					args = []string{"launch", "--seat", "sample"}
				}
			}
			domain := map[string]any{"prefix": verb, "writer": "new"}
			if tc.read {
				domain["reads"] = []string{verb}
			} else {
				domain["written_by"] = []string{verb}
			}
			table["routes"] = map[string]string{verb: "new"}
			table["domains"] = map[string]any{"utilization": domain}
			// Deliberately different budgets: ready_wait_ms is not timeout_ms.
			table["services"] = map[string]any{"fleetd": map[string]any{"product": "fleet",
				"socket": "fleetd-front/run/fleetd.sock", "timeout_ms": 200, "ready_wait_ms": tc.bound}}
			estate, entry := plantPair(t, buildClient(t), table)
			env := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}
			if tc.launch != "" {
				// A mixed release may run a local helper before dialing. Stand it in
				// with a counter that leaves no file and cannot touch a real seat.
				door := filepath.Join(estate, "releases", testNew, enrolDoorFile)
				if err := os.MkdirAll(filepath.Dir(door), 0o700); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(door, []byte("#!/bin/sh\nprintf 'prepared\\n' >&2\n"), 0o700); err != nil {
					t.Fatal(err)
				}
			}
			home, err := os.MkdirTemp("", "fr")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { os.RemoveAll(home) })
			root := filepath.Join(home, "_global", "fleetd-front")
			path := filepath.Join(root, "run", "fleetd.sock")
			if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
				t.Fatal(err)
			}
			if err := os.WriteFile(filepath.Join(root, "state.sqlite3"), nil, 0o600); err != nil {
				t.Fatal(err)
			}
			ln, err := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { ln.Close() })
			if tc.steps == nil {
				ln.SetUnlinkOnClose(false) // a down socket in an estate that has served
				ln.Close()
			}
			if tc.stopped {
				record := filepath.Join(root, phaseFile)
				selfPhase(t, root, "ready")
				ready, _ := os.ReadFile(record)
				boot, _ := bootAndTick(t)
				os.WriteFile(record, fmt.Appendf(nil, `{"phase":"stopping","asked":"terminate","boot_id":%q,"since":%d}`, boot, time.Now().Unix()), 0o600)
				os.Rename(path, path+".away")
				time.AfterFunc(300*time.Millisecond, func() {
					os.Rename(path+".away", path)
					os.WriteFile(record, ready, 0o600)
				})
			}
			type tally struct{ connects, requests int }
			done := make(chan tally, 1)
			go func() {
				var n tally
				defer func() { done <- n }()
				for {
					c, err := ln.AcceptUnix()
					if err != nil {
						return
					}
					step := tc.steps[min(n.connects, len(tc.steps)-1)]
					n.connects++
					c.SetDeadline(time.Now().Add(time.Second))
					if readinessExchange(c, step) {
						n.requests++
					}
					c.Close()
				}
			}()
			start := time.Now()
			out, stderr, code := runEntry(t, home, entry, env, args...)
			elapsed := time.Since(start)
			if tc.launch != "" && strings.Count(stderr, "prepared\n") != 1 {
				t.Errorf("want exactly one local preparation, stderr %q", stderr)
			}
			ln.Close()
			got := <-done
			if code != tc.code || !strings.Contains(stderr, tc.stderr) ||
				(code == 0 && !strings.Contains(out, "utilization: served")) || (code != 0 && out != "") {
				t.Errorf("exit %d, stdout %q, stderr %q; want exit %d and stderr containing %q", code, out, stderr, tc.code, tc.stderr)
			}
			if got.requests != tc.requests || (tc.name == "never ready" && got.connects < 2) ||
				(tc.name != "never ready" && got.connects != tc.connects) {
				t.Errorf("%+v; want %d connections and %d verb requests", got, tc.connects, tc.requests)
			}
			if elapsed < tc.minTime || (tc.maxTime > 0 && elapsed > tc.maxTime) {
				t.Errorf("took %s, want at least %s and at most %s (0 = unbounded test assertion)", elapsed, tc.minTime, tc.maxTime)
			}
		})
	}
}

func readinessExchange(c net.Conn, step string) bool {
	var hello map[string]any
	if proto.ReadFrame(c, &hello) != nil || step == "reset" {
		return false
	}
	if step == "stall" {
		io.Copy(io.Discard, c) // wait for the client to abandon the hello
		return false
	}
	if proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version, "server": "fake-front",
		"min_proto": 1, "max_proto": 1, "domain_id": "test-domain", "challenge": "test-challenge"}) != nil {
		return false
	}
	var req proto.Request
	if proto.ReadFrame(c, &req) != nil || req.Op != "cli.run" {
		return false
	}
	switch step {
	case "unsupported":
		proto.WriteFrame(c, map[string]any{"ok": false, "error": "unsupported_field"})
	case "drop": // read the write then close; it might already have committed
	default:
		proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{"lines": []string{"utilization: served"}, "rc": 0}})
	}
	return true
}
