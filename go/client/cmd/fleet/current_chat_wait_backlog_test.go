package main

import (
	"encoding/json"
	"fmt"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func listenChatWaitFixture(t *testing.T, path string, handler func(req map[string]any) proto.Response, calls int) func() {
	t.Helper()
	ln, err := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = ln.Close() })
	done := make(chan error, 1)
	go func() {
		for i := 0; i < calls; i++ {
			_ = ln.SetDeadline(time.Now().Add(5 * time.Second))
			conn, err := ln.AcceptUnix()
			if err != nil {
				done <- err
				return
			}
			err = func() error {
				defer conn.Close()
				_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
				var hello, req map[string]any
				if err := proto.ReadFrame(conn, &hello); err != nil {
					return err
				}
				ack := json.RawMessage(`{"ok":true,"proto":1,"server":"fixture","min_proto":1,"max_proto":1,"domain_id":"local","challenge":"00112233445566778899aabbccddeeff"}`)
				if err := proto.WriteFrame(conn, ack); err != nil {
					return err
				}
				if err := proto.ReadFrame(conn, &req); err != nil {
					return err
				}
				return proto.WriteFrame(conn, handler(req))
			}()
			if err != nil {
				done <- err
				return
			}
		}
		done <- nil
	}()
	return func() {
		t.Helper()
		if err := <-done; err != nil {
			t.Fatalf("chat wait fixture: %v", err)
		}
	}
}

func TestCurrentChatWaitPrintsBacklogDigestAndKeepsBlocking(t *testing.T) {
	dir, err := os.MkdirTemp("", "cwb-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	sockPath := filepath.Join(dir, "fleetd.sock")
	keyFile := writeSeatKey(t)
	digestLine := "[fleet chat] backlog for alice: 74 unread rows before arm (main-watch 25, ask-close 24, reaper 15, bob 10) — fleet chat wait --seat alice --caught-up"
	wakeLine := "[fleet chat #ops → alice @2026-12-07T12:00:00Z] bob: @alice [ACT] handle this now"
	step := 0
	check := listenChatWaitFixture(t, sockPath, func(req map[string]any) proto.Response {
		step++
		switch step {
		case 1:
			if req["op"] != "chat.wait" || req["token"] != nil {
				return proto.Response{OK: false, Error: "bad_req", Detail: fmt.Sprintf("step 1: %v", req)}
			}
			raw, _ := json.Marshal(map[string]any{"ring": nil, "digest": digestLine, "token": "inst:1", "timed_out": false})
			return proto.Response{OK: true, Data: raw}
		case 2:
			if req["op"] != "chat.wait" || req["token"] != "inst:1" {
				return proto.Response{OK: false, Error: "bad_req", Detail: fmt.Sprintf("step 2: %v", req)}
			}
			raw, _ := json.Marshal(map[string]any{"ring": "ring001", "line": wakeLine, "token": "inst:2", "timed_out": false})
			return proto.Response{OK: true, Data: raw}
		default:
			if req["op"] != "chat.rung" || req["ring"] != "ring001" {
				return proto.Response{OK: false, Error: "bad_req", Detail: fmt.Sprintf("step 3: %v", req)}
			}
			raw, _ := json.Marshal(map[string]any{"moved": 1, "ring": "ring001"})
			return proto.Response{OK: true, Data: raw}
		}
	}, 3)
	out, stderr, rc := runCLIEnv(t, nil, "", "chat", "wait", "--seat", "alice", "--sock", sockPath, "--key-file", keyFile, "--timeout", "10")
	check()
	if rc != 0 {
		t.Fatalf("expected rc=0, got %d stderr=%q stdout=%q", rc, stderr, out)
	}
	lines := strings.Split(strings.TrimSpace(out), "\n")
	if len(lines) != 2 || lines[0] != digestLine || lines[1] != wakeLine {
		t.Fatalf("expected digest line followed by wake line, got %q", out)
	}
}

func TestCurrentChatWaitCaughtUpFlagCallsChatCaughtUp(t *testing.T) {
	dir, err := os.MkdirTemp("", "cwc-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(dir) })
	sockPath := filepath.Join(dir, "fleetd.sock")
	keyFile := writeSeatKey(t)
	check := listenChatWaitFixture(t, sockPath, func(req map[string]any) proto.Response {
		if req["op"] != "chat.caught_up" {
			return proto.Response{OK: false, Error: "bad_op", Detail: fmt.Sprintf("got %v", req["op"])}
		}
		raw, _ := json.Marshal(map[string]any{"lines": []string{"[fleet chat] caught up alice in 2 rooms: passed over 74 rows (74 addressed to you)"}, "notes": []string{}, "rc": 0})
		return proto.Response{OK: true, Data: raw}
	}, 1)
	out, stderr, rc := runCLIEnv(t, nil, "", "chat", "wait", "--seat", "alice", "--caught-up", "--sock", sockPath, "--key-file", keyFile)
	check()
	if rc != 0 || !strings.Contains(out, "caught up alice") {
		t.Fatalf("expected caught-up output rc=0, got rc=%d stdout=%q stderr=%q", rc, out, stderr)
	}
}
