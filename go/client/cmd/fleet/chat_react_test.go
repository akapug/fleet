package main

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

func TestChatReactArgsAndRoute(t *testing.T) {
	if _, ok := routeHandlers["fleet chat react"]; !ok {
		t.Fatal("routeHandlers missing fleet chat react")
	}
	if u := localUsage("fleet chat react"); !strings.Contains(u, "fleet chat react ID EMOJI") {
		t.Fatalf("unexpected usage: %q", u)
	}
	if got := sock.OpDeadlineMs("", "chat.react"); got != sock.OpDeadlineWriteMs {
		t.Fatalf("OpDeadlineMs(chat.react) = %d, want %d", got, sock.OpDeadlineWriteMs)
	}
	tr, fields, err := parseChatReactArgs([]string{"a0000001", ":thumbsup:", "--room", "ops", "--no-ack", "--sha", "deadbeef", "--task=task/24106", "--reply", "b0000002", "--seat", "alice", "--sock", "/tmp/x.sock", "--timeout", "5000"})
	if err != nil {
		t.Fatalf("parseChatReactArgs failed: %v", err)
	}
	if tr.sock != "/tmp/x.sock" || tr.timeoutMs != 5000 || !tr.timed {
		t.Fatalf("unexpected transport: %#v", tr)
	}
	if fields["id"] != "a0000001" || fields["emoji"] != ":thumbsup:" || fields["room"] != "ops" || fields["no_ack"] != true || fields["sha"] != "deadbeef" || fields["task"] != "task/24106" || fields["reply"] != "b0000002" || fields["seat"] != "alice" {
		t.Fatalf("unexpected fields: %#v", fields)
	}
	if _, _, err := parseChatReactArgs([]string{"only-id"}); err == nil {
		t.Fatal("expected error with missing emoji")
	}
	if _, _, err := parseChatReactArgs([]string{"id", "👍", "--bogus"}); err == nil {
		t.Fatal("expected error on unknown flag")
	}
}

func TestChatReactDispatchEndToEnd(t *testing.T) {
	dir, err := os.MkdirTemp("/tmp", "react")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	sockPath := filepath.Join(dir, "front.sock")
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	gotReq := make(chan map[string]any, 1)
	go func() {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		conn.SetDeadline(time.Now().Add(5 * time.Second))
		var hello, req map[string]any
		if proto.ReadFrame(conn, &hello) != nil ||
			proto.WriteFrame(conn, map[string]any{
				"ok": true, "proto": proto.Version, "min_proto": proto.Version,
				"max_proto": proto.Version, "domain_id": "synthetic", "challenge": "synthetic",
			}) != nil ||
			proto.ReadFrame(conn, &req) != nil {
			return
		}
		gotReq <- req
		proto.WriteFrame(conn, map[string]any{
			"ok": true,
			"data": map[string]any{
				"lines": []string{"fleet chat [#ops] reacted 👍 on a0000001 (acked)"},
				"notes": []string{},
				"rc":    0,
			},
		})
	}()
	stdout, stderr, rc := runCLI(t, "", "chat", "react", "a0000001", ":thumbsup:", "--room", "ops", "--sha", "deadbeef", "--sock", sockPath, "--key-file", writeSeatKey(t))
	if rc != 0 {
		t.Fatalf("fleetc chat react rc=%d out=%q err=%q", rc, stdout, stderr)
	}
	if !strings.Contains(stdout, "fleet chat [#ops] reacted 👍 on a0000001 (acked)") {
		t.Fatalf("unexpected stdout: %q", stdout)
	}
	req := <-gotReq
	if req["op"] != "chat.react" || req["id"] != "a0000001" || req["emoji"] != ":thumbsup:" || req["room"] != "ops" || req["sha"] != "deadbeef" {
		t.Fatalf("unexpected chat.react request: %#v", req)
	}
}
