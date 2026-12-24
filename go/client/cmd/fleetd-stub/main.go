// fleetd-stub — a STAND-IN fleetd for client budget tests only.
//
// This is NOT fleetd. fleetd is fleet-demopb-codex's skeleton slice (socket,
// handshake, SQLite, chat domain). This stub exists so the client has a
// peer to measure against before fleetd lands: it implements hello/ping/hook
// from client/PROTOCOL.md and answers hook with a fixed action string.
//
//	fleetd-stub -sock PATH [-hook-action TEXT] [-hook-delay MS]
package main

import (
	"flag"
	"fmt"
	"net"
	"os"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func main() {
	sockPath := flag.String("sock", "", "unix socket path (required)")
	hookAction := flag.String("hook-action", "stub-injection", "action text for hook ops")
	hookDelay := flag.Int("hook-delay", 0, "artificial hook latency ms")
	flag.Parse()
	if *sockPath == "" {
		fmt.Fprintln(os.Stderr, "fleetd-stub: -sock required")
		os.Exit(2)
	}
	os.Remove(*sockPath)
	ln, err := net.Listen("unix", *sockPath)
	if err != nil {
		fmt.Fprintln(os.Stderr, "fleetd-stub: listen:", err)
		os.Exit(1)
	}
	defer os.Remove(*sockPath)
	fmt.Fprintf(os.Stderr, "fleetd-stub: listening %s\n", *sockPath)
	for {
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		go serve(conn, *hookAction, time.Duration(*hookDelay)*time.Millisecond)
	}
}

func serve(conn net.Conn, action string, delay time.Duration) {
	defer conn.Close()
	var h proto.Request // hello arrives as a plain object; decode loosely
	var raw map[string]any
	if err := proto.ReadFrame(conn, &raw); err != nil {
		return
	}
	if op, _ := raw["op"].(string); op != "hello" {
		return
	}
	ack := map[string]any{
		"ok": true, "proto": proto.Version, "server": "fleetd-stub/0.1",
		"min_proto": 1, "max_proto": 1,
	}
	if err := proto.WriteFrame(conn, ack); err != nil {
		return
	}
	var req proto.Request
	if err := proto.ReadFrame(conn, &req); err != nil {
		return
	}
	_ = h
	switch req.Op {
	case "ping":
		proto.WriteFrame(conn, proto.Response{OK: true, Data: []byte(
			fmt.Sprintf(`{"server_time_ms":%d,"proto":%d}`, time.Now().UnixMilli(), proto.Version))})
	case "hook":
		if delay > 0 {
			time.Sleep(delay)
		}
		proto.WriteFrame(conn, proto.Response{OK: true, Action: action})
	default:
		proto.WriteFrame(conn, proto.Response{OK: false, Error: "unknown op " + req.Op})
	}
}
