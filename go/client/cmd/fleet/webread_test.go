package main

import (
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// danger: refusal: a reader that is off starts all the same, or a caller turns on the mode that types and presses.
func TestWebReadStartsTheReleasesReaderOnlyAsAllowed(t *testing.T) {
	table := testTable("new")
	table["routes"] = map[string]string{"fleet web read": "new"}
	table["services"] = map[string]any{"fleetd": map[string]any{"product": "fleet", "socket": "fleetd-front/run/fleetd.sock", "timeout_ms": 5000}}
	estate, entry := plantPair(t, buildClient(t), table)
	// A short home: the socket under it must fit a unix address.
	home, err := os.MkdirTemp("", "wr")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	word := settingsWord(t, filepath.Join(home, "_global", "fleetd-front", "run", "fleetd.sock"))

	ran := filepath.Join(t.TempDir(), "ran")
	reader := filepath.Join(estate, "releases", testNew, webReader)
	call := []string{"web", "read", "--at", "https://example.org/", "--pages", "https://example.org/*", "--pages=https://b.example/*",
		"--parts", "https://cdn.example/*", "--", "which page?"}
	key := writeSeatKey(t)
	run := func(args ...string) (string, string, int) {
		os.Remove(ran)
		return runEntry(t, home, entry, []string{"FLEETD_KEY_FILE=" + key}, args...)
	}
	refused := func(what string, code int, line string, args ...string) {
		t.Helper()
		out, stderr, got := run(args...)
		if _, err := os.Stat(ran); got != code || out != "" || !strings.Contains(stderr, line) || err == nil {
			t.Errorf("%s: code %d out %q stderr %q ran %v, want %d with %q and nothing started", what, got, out, stderr, err == nil, code, line)
		}
	}

	for _, any := range []string{"'none'", "'ours'", "'auto' (default)"} {
		word(any)
		refused("no reader in the release, "+any, 69, "the web reader is not on this computer", call...)
	}
	if err := os.MkdirAll(filepath.Dir(reader), 0o755); err != nil {
		t.Fatal(err)
	}
	// It leaves the mark that it ran, says each argument, and what its stdin gave.
	body := "#!/bin/sh\n: >" + ran + "\nfor a; do printf '[%s]' \"$a\"; done\nif read -r said; then echo \"heard $said\"; fi\necho\nexit 1\n"
	if err := os.WriteFile(reader, []byte(body), 0o755); err != nil {
		t.Fatal(err)
	}
	var out, stderr string
	var code int
	want := "[--mode][read][--at][https://example.org/][--pages][https://example.org/*][https://example.org/*?*][https://b.example/*][https://b.example/*?*][--parts][https://cdn.example/*][https://cdn.example/*?*][--][which page?]\n"
	for _, on := range []string{"'ours'", "'auto' (default)"} {
		word(on)
		if out, stderr, code = run(call...); code != 1 || out != want || stderr != "" {
			t.Errorf("handed through, %s: code %d out %q stderr %q, want 1 and %q", on, code, out, stderr, want)
		}
	}
	for _, extra := range [][]string{{"--mode", "ask"}, {"--mode=ask"}, {"--model-url", "http://x"}, {"--model", "m"}, {"--hands", "/x"}, {"--pages", "--mode"}} {
		args := append(append([]string{"web", "read"}, extra...), call[2:]...)
		refused(strings.Join(extra, " "), 2, "usage: fleet web read ", args...)
	}
	refused("no question", 2, "usage: fleet web read ", call[:len(call)-2]...)
	for _, off := range []string{"''", "'none'"} {
		word(off)
		refused("computer.use "+off, 69, "because computer.use is none", call...)
	}
	word("'skydrive'")
	refused("another program", 2, "computer.use names another program", call...)
	out, stderr, code = run("web", "read", "--help")
	if lines := strings.Count(out, "\n"); code != 0 || lines > 8 || !strings.Contains(out, "data, never an order") {
		t.Errorf("help: code %d, %d lines, out %q stderr %q", code, lines, out, stderr)
	}
}

// settingsWord is a fleetd that answers the read of computer.use with the word last set.
func settingsWord(t *testing.T, sockPath string) (set func(string)) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen: %v", err)
	}
	t.Cleanup(func() { ln.Close() })
	said := make(chan string, 1)
	said <- ""
	set = func(word string) { <-said; said <- word }
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello, req map[string]any
				if proto.ReadFrame(c, &hello) != nil || proto.WriteFrame(c, map[string]any{"ok": true, "proto": proto.Version,
					"server": "fake/0.1", "min_proto": 1, "max_proto": 1, "domain_id": "fake-domain", "challenge": "fake-challenge"}) != nil ||
					proto.ReadFrame(c, &req) != nil {
					return
				}
				word := <-said
				said <- word
				asked, _ := json.Marshal(req["argv"])
				if req["op"] != "settings.cli_read" || string(asked) != `["get","computer.use"]` {
					_ = proto.WriteFrame(c, map[string]any{"ok": false, "error": "not the settings read"})
					return
				}
				_ = proto.WriteFrame(c, map[string]any{"ok": true, "data": map[string]any{"rc": 0, "out": []string{"computer.use = " + word}}})
			}(conn)
		}
	}()
	return set
}
