package main

import (
	"encoding/json"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// danger: refusal: shortened hook lines rely on fleetc hook --event resolving the default seat socket, event waiting times, and front-seats pin; losing any silently breaks Stop holds or pin routing.
func TestHookShortLineResolvesSocketTimingsAndPin(t *testing.T) {
	root, err := os.MkdirTemp("", "fh-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(root) })
	global := filepath.Join(root, ".fleet", "_global")
	estate := filepath.Join(global, "artifacts", "fleet", "runtime")
	relA, relB := filepath.Join(estate, "releases", "aaaa"), filepath.Join(estate, "releases", "bbbb")
	for _, d := range []string{filepath.Join(relA, "bin"), filepath.Join(relB, "bin"),
		filepath.Join(global, "artifacts", "fleet", "front-seats"), filepath.Join(global, "fleetd-front", "run")} {
		if err := os.MkdirAll(d, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	raw, err := os.ReadFile(buildClient(t))
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(relA, "bin", "fleetc"), raw, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(filepath.Join("releases", "aaaa"), filepath.Join(estate, "live")); err != nil {
		t.Fatal(err)
	}
	sockPath := filepath.Join(global, "fleetd-front", "run", "fleetd-seat.sock")
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatal(err)
	}
	defer ln.Close()
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var msg map[string]any
				if proto.ReadFrame(c, &msg) != nil {
					return
				}
				_ = proto.WriteFrame(c, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version, Server: "fake", DomainID: "d", Challenge: "00"})
				if proto.ReadFrame(c, &msg) != nil {
					return
				}
				time.Sleep(2200 * time.Millisecond)
				exit2 := 2
				_ = proto.WriteFrame(c, proto.Response{OK: true, Stderr: "[fleet stop-guard] Stop held: No beacon armed\n", Exit: &exit2})
			}(c)
		}
	}()

	liveBin := filepath.Join(estate, "live", "bin", "fleetc")
	cmd := exec.Command(liveBin, "hook", "--event", "Stop")
	cmd.Env = []string{"PATH=" + os.Getenv("PATH"), "HOME=" + filepath.Join(root, "other-home")}
	cmd.Stdin = strings.NewReader(`{"hook_event_name":"Stop","session_id":"s1"}`)
	out, err := cmd.CombinedOutput()
	if cmd.ProcessState == nil || cmd.ProcessState.ExitCode() != 2 || !strings.Contains(string(out), "[fleet stop-guard] Stop held: No beacon armed") {
		t.Fatalf("short Stop hook: err=%v exit=%v out=%q", err, cmd.ProcessState, out)
	}

	pinOut := filepath.Join(root, "pin.json")
	pinScript := "#!/bin/sh\nprintf '{\"args\":\"%s\",\"p\":\"%s\",\"r\":\"%s\",\"s\":\"%s\"}\\n' \"$*\" \"${FLEET_HOOK_PATIENCE_MS-}\" \"${FLEET_HOOK_RESTART_WAIT_MS-}\" \"${FLEET_HOOK_STOP_WAIT_MS-}\" > " + pinOut + "\n"
	if err := os.WriteFile(filepath.Join(relB, "bin", "fleetc"), []byte(pinScript), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(relB, filepath.Join(global, "artifacts", "fleet", "front-seats", "pinned-seat")); err != nil {
		t.Fatal(err)
	}
	cmd2 := exec.Command(liveBin, "hook", "--event", "PreToolUse")
	cmd2.Env = []string{"PATH=" + os.Getenv("PATH"), "HOME=" + filepath.Join(root, "other-home"), "FLEET_CHAT_NAME=pinned-seat"}
	cmd2.Stdin = strings.NewReader(`{"hook_event_name":"PreToolUse","tool_name":"Bash"}`)
	if out2, err := cmd2.CombinedOutput(); err != nil {
		t.Fatalf("pinned PreToolUse: %v: %s", err, out2)
	}
	seenRaw, err := os.ReadFile(pinOut)
	if err != nil {
		t.Fatalf("pinned binary did not run: %v", err)
	}
	var seen map[string]string
	if err := json.Unmarshal(seenRaw, &seen); err != nil {
		t.Fatalf("bad pin json %q: %v", seenRaw, err)
	}
	if !strings.Contains(seen["args"], "--sock "+sockPath) || !strings.Contains(seen["args"], "--timeout 8000") || !strings.Contains(seen["args"], "--hello 2000") ||
		seen["p"] != "8000" || seen["r"] != "3000" || seen["s"] != "48000" {
		t.Fatalf("pinned resolved flags/env wrong: %+v", seen)
	}
}
