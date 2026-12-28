package main

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"

	"github.com/akapug/fleet/client/internal/ownkey"
)

func TestANewSeatsKeyIsMadeByTheReleasesOwnFleetd(t *testing.T) {
	const ran = "door: tick seat_keys --seat sample --enrol-only --apply\n"
	const command = "tick seat_keys --seat sample --enrol-only --apply`"
	for _, tc := range []struct {
		name  string
		args  []string
		front int    // the exit the front answers the verb with
		door  string // the stand-in's exit, "" when the release has no bin/fleetd
		key   bool   // the seat has its own key file already
		runs  int
		owed  bool
	}{
		{name: "add", args: []string{"seat", "add", "sample", "--harness", "vendor-cli"}, door: "0", runs: 1},
		{name: "add, its flags first", args: []string{"seat", "add", "--harness", "vendor-cli", "--replace", "sample"}, door: "0", runs: 1},
		{name: "spawn", args: []string{"seat", "spawn", "sample"}, door: "0", runs: 1},
		{name: "spawn, its flags first", args: []string{"seat", "spawn", "--no-first-turn", "--model", "m", "sample"}, door: "0", runs: 1},
		{name: "seat launch", args: []string{"seat", "launch", "sample"}, door: "0", runs: 1},
		{name: "launch", args: []string{"launch", "--seat", "sample"}, door: "0", runs: 1},
		{name: "add, refused by the pass", args: []string{"seat", "add", "sample", "--harness", "vendor-cli"}, door: "1", runs: 1},
		{name: "add, the pass died", args: []string{"seat", "add", "sample", "--harness", "vendor-cli"}, door: "101", runs: 1, owed: true},
		{name: "add, no fleetd in the release", args: []string{"seat", "add", "sample", "--harness", "vendor-cli"}, owed: true},
		{name: "spawn, no fleetd in the release", args: []string{"seat", "spawn", "sample"}, owed: true},
		{name: "add, refused by the front", args: []string{"seat", "add", "sample", "--harness", "vendor-cli"}, front: 1, door: "0"},
		{name: "add of a seat with a key", args: []string{"seat", "add", "sample", "--harness", "vendor-cli", "--replace"}, door: "0", key: true},
		{name: "add, planned", args: []string{"seat", "add", "sample", "--harness", "vendor-cli", "--dry-run"}, door: "0"},
		{name: "spawn, planned", args: []string{"seat", "spawn", "sample", "--print"}, door: "0"},
		{name: "spawn, dry run, no fleetd", args: []string{"seat", "spawn", "sample", "--dry-run"}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			verb := "fleet " + strings.Join(tc.args[:2], " ")
			if tc.args[0] == "launch" {
				verb = "fleet launch"
			}
			table := testTable("new")
			table["routes"] = map[string]string{verb: "new"}
			table["domains"] = map[string]any{"seat": map[string]any{"prefix": verb, "writer": "new", "written_by": []string{verb}}}
			estate, entry := plantPair(t, buildClient(t), table)
			fleetd := filepath.Join(estate, "releases", testNew, "bin", "fleetd")
			if tc.door != "" {
				body := "#!/bin/sh\nprintf 'door: %s\\n' \"$*\" >&2\nexit " + tc.door + "\n"
				if err := os.WriteFile(fleetd, []byte(body), 0o700); err != nil {
					t.Fatal(err)
				}
			}
			home, err := os.MkdirTemp("", "sk")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { os.RemoveAll(home) })
			global := filepath.Join(home, "_global")
			if err := os.MkdirAll(filepath.Join(global, ownkey.KeyDir), 0o700); err != nil {
				t.Fatal(err)
			}
			if tc.key {
				if err := os.WriteFile(keyOf(global, "sample"), []byte("{}"), 0o600); err != nil {
					t.Fatal(err)
				}
			}
			answerSeatVerbs(t, filepath.Join(global, "fleetd-front", "run", "fleetd.sock"), tc.front)
			_, stderr, code := runEntry(t, home, entry, []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}, tc.args...)
			if code != tc.front {
				t.Errorf("exit %d, want the front's own %d: the key never fails the verb; stderr %q", code, tc.front, stderr)
			}
			if got := strings.Count(stderr, ran); got != tc.runs || strings.Count(stderr, "door: ") != tc.runs {
				t.Errorf("the pass ran %d time(s), want %d with exactly its words; stderr %q", got, tc.runs, stderr)
			}
			var owed []string
			for _, line := range strings.Split(stderr, "\n") {
				if strings.Contains(line, command) {
					owed = append(owed, line)
				}
			}
			if want := map[bool]int{true: 1}[tc.owed]; len(owed) != want || strings.Contains(stderr, "move_seat") {
				t.Errorf("%d line(s) name the command that makes the key, want %d; stderr %q", len(owed), want, stderr)
			}
			if tc.owed && len(owed) == 1 && !strings.Contains(owed[0], "sample's own key is owed") {
				t.Errorf("the line does not say what is owed: %q", owed[0])
			}
		})
	}
}

// answerSeatVerbs is a front on sock that answers every verb with exit rc.
func answerSeatVerbs(t *testing.T, sock string, rc int) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(sock), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			c.SetDeadline(time.Now().Add(10 * time.Second))
			var hello map[string]any
			var req proto.Request
			if proto.ReadFrame(c, &hello) == nil && proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version,
				"server": "fake-front", "min_proto": 1, "max_proto": 1, "domain_id": "test-domain", "challenge": "test-challenge"}) == nil &&
				proto.ReadFrame(c, &req) == nil {
				proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{"lines": []string{"seat: served"}, "rc": rc}})
			}
			c.Close()
		}
	}()
}
