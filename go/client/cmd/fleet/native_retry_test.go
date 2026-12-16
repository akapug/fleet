package main

import (
	"bytes"
	"encoding/json"
	"fmt"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

func TestChatRetryDoesNotFallbackAfterNativePostConnectDrop(t *testing.T) {
	dir, err := os.MkdirTemp("", "nr-")
	if err != nil {
		t.Fatalf("MkdirTemp: %v", err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })

	keyPath := filepath.Join(dir, "seat.json")
	keyDoc := `{"seed_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` +
		`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",` +
		`"public_key_hex":"335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"}`
	if err := os.WriteFile(keyPath, []byte(keyDoc), 0o600); err != nil {
		t.Fatal(err)
	}

	// Primary mock server (must NEVER be hit after native post-connect drop).
	primarySock := filepath.Join(dir, "fleetd.sock")
	primaryLn, err := net.Listen("unix", primarySock)
	if err != nil {
		t.Fatalf("listen primary: %v", err)
	}
	var primaryHits atomic.Int32
	primaryDone := make(chan struct{})
	go func() {
		defer close(primaryDone)
		for {
			c, err := primaryLn.Accept()
			if err != nil {
				return
			}
			primaryHits.Add(1)
			go func(conn net.Conn) {
				defer conn.Close()
				var h map[string]any
				if proto.ReadFrame(conn, &h) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{
					OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "primary", DomainID: "test", Challenge: "00112233",
				})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				data, _ := json.Marshal(map[string]any{"name": "primary-seat"})
				_ = proto.WriteFrame(conn, proto.Response{OK: true, Data: data})
			}(c)
		}
	}()
	defer func() {
		primaryLn.Close()
		<-primaryDone
	}()

	// Native mock server accepts connection, completes hello, then drops on request read.
	nativeSock := filepath.Join(dir, "fleetd-native.sock")
	nativeLn, err := net.Listen("unix", nativeSock)
	if err != nil {
		t.Fatalf("listen native: %v", err)
	}
	var nativeHits atomic.Int32
	nativeDone := make(chan struct{})
	go func() {
		defer close(nativeDone)
		for {
			c, err := nativeLn.Accept()
			if err != nil {
				return
			}
			nativeHits.Add(1)
			go func(conn net.Conn) {
				defer conn.Close()
				var h map[string]any
				if proto.ReadFrame(conn, &h) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{
					OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "native", DomainID: "test", Challenge: "00112233",
				})
				// Drop connection before answering request (post-connect transport drop).
			}(c)
		}
	}()
	defer func() {
		nativeLn.Close()
		<-nativeDone
	}()

	t.Setenv(sock.EnvNativeSock, nativeSock)
	setRouteWords(t, primarySock, "ops", "session.whoami")

	_, err = chatRetry(primarySock, keyPath, 500*time.Millisecond, 2*time.Second, proto.Request{
		Op:     "session.whoami",
		Fields: map[string]any{},
	})
	if err == nil {
		t.Fatal("expected error after native post-connect drop, got nil")
	}
	if !sock.IsNativePostConnect(err) {
		t.Fatalf("expected sock.IsNativePostConnect(err)=true, got %T: %v", err, err)
	}
	if nativeHits.Load() != 1 {
		t.Fatalf("native hits=%d, want 1 (outer retry loop must not retry post-connect native failure)", nativeHits.Load())
	}
	if primaryHits.Load() != 0 {
		t.Fatalf("primary hits=%d, want 0 (must never fall back to primary after native connect)", primaryHits.Load())
	}
}

func TestHookCLIUsesNativeEndpointAndNeverFallsBackPostConnect(t *testing.T) {
	state, err := os.MkdirTemp("", "hn-")
	if err != nil {
		t.Fatalf("MkdirTemp: %v", err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	primarySock := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(primarySock), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, "state.sqlite3"), []byte("store"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}

	// Primary mock hook server.
	primaryLn, err := net.Listen("unix", primarySock)
	if err != nil {
		t.Fatalf("listen primary: %v", err)
	}
	var primaryHits atomic.Int32
	primaryDone := make(chan struct{})
	go func() {
		defer close(primaryDone)
		for {
			c, err := primaryLn.Accept()
			if err != nil {
				return
			}
			primaryHits.Add(1)
			go func(conn net.Conn) {
				defer conn.Close()
				var h map[string]any
				if proto.ReadFrame(conn, &h) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{
					OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "primary", DomainID: "test", Challenge: "00112233",
				})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.Response{OK: true, Action: "primary-hook-ok"})
			}(c)
		}
	}()
	defer func() {
		primaryLn.Close()
		<-primaryDone
	}()

	// Native mock hook server.
	nativeSock := filepath.Join(filepath.Dir(primarySock), "fleetd-native.sock")
	nativeLn, err := net.Listen("unix", nativeSock)
	if err != nil {
		t.Fatalf("listen native: %v", err)
	}
	var nativeHits atomic.Int32
	nativeDone := make(chan struct{})
	go func() {
		defer close(nativeDone)
		for {
			c, err := nativeLn.Accept()
			if err != nil {
				return
			}
			nativeHits.Add(1)
			go func(conn net.Conn) {
				defer conn.Close()
				var h map[string]any
				if proto.ReadFrame(conn, &h) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{
					OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "native", DomainID: "test", Challenge: "00112233",
				})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.Response{OK: true, Action: "native-hook-ok"})
			}(c)
		}
	}()
	defer func() {
		nativeLn.Close()
		<-nativeDone
	}()

	// 0. Tooth 1 (HOLD 6e07dee1edcd): Stop with the route's events empty reaches primary directly.
	t.Setenv(sock.EnvNativeSock, nativeSock)
	setRouteWords(t, primarySock, "ops", "hook.policy")
	setRouteWords(t, primarySock, "events", "")
	stopStdin := `{"hook_event_name":"Stop"}`
	out0, errOut0, rc0 := runCLI(t, stopStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if rc0 != 0 || out0 != "primary-hook-ok" {
		t.Fatalf("Stop with empty native hook events failed: rc=%d out=%q err=%q", rc0, out0, errOut0)
	}
	if nativeHits.Load() != 0 || primaryHits.Load() != 1 {
		t.Fatalf("hits native=%d primary=%d, want 0/1 (Stop must hit primary directly)", nativeHits.Load(), primaryHits.Load())
	}

	// 1. Opted-in event via the route's events=UserPromptSubmit -> hookStdin (UserPromptSubmit) hits native, primary untouched.
	setRouteWords(t, primarySock, "events", "UserPromptSubmit")
	out, errOut, rc := runCLI(t, hookStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if rc != 0 || out != "native-hook-ok" {
		t.Fatalf("native hook failed: rc=%d out=%q err=%q", rc, out, errOut)
	}
	if nativeHits.Load() != 1 || primaryHits.Load() != 1 {
		t.Fatalf("hits native=%d primary=%d, want 1/1", nativeHits.Load(), primaryHits.Load())
	}

	// 2. Absent native socket -> falls back pre-byte to primary.
	t.Setenv(sock.EnvNativeSock, filepath.Join(state, "run", "missing-native.sock"))
	out2, errOut2, rc2 := runCLI(t, hookStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if rc2 != 0 || out2 != "primary-hook-ok" {
		t.Fatalf("fallback hook failed: rc=%d out=%q err=%q", rc2, out2, errOut2)
	}
	if primaryHits.Load() != 2 {
		t.Fatalf("primaryHits=%d, want 2", primaryHits.Load())
	}

	// 3. Post-connect drop on native socket -> never falls back to primary.
	dropSock := filepath.Join(filepath.Dir(primarySock), "drop-native.sock")
	dropLn, err := net.Listen("unix", dropSock)
	if err != nil {
		t.Fatalf("listen drop: %v", err)
	}
	var dropHits atomic.Int32
	dropDone := make(chan struct{})
	go func() {
		defer close(dropDone)
		for {
			c, err := dropLn.Accept()
			if err != nil {
				return
			}
			dropHits.Add(1)
			c.Close()
		}
	}()
	defer func() {
		dropLn.Close()
		<-dropDone
	}()
	t.Setenv(sock.EnvNativeSock, dropSock)
	_, _, _ = runCLI(t, hookStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if dropHits.Load() != 1 || primaryHits.Load() != 2 {
		t.Fatalf("dropHits=%d primaryHits=%d, want 1/2 (post-connect drop must not fall back)", dropHits.Load(), primaryHits.Load())
	}
}

func TestHookCLIRetriesPrimaryOnNativeZeroSideEffectRefusalOnly(t *testing.T) {
	state, err := os.MkdirTemp("", "hz-")
	if err != nil {
		t.Fatalf("MkdirTemp: %v", err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	primarySock := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(primarySock), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, "state.sqlite3"), []byte("store"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}

	// Primary mock Stop guard holds the unread row with exit=2.
	exit2 := 2
	var dropPrimary atomic.Bool
	primaryLn, err := net.Listen("unix", primarySock)
	if err != nil {
		t.Fatalf("listen primary: %v", err)
	}
	var primaryHits atomic.Int32
	primaryDone := make(chan struct{})
	go func() {
		defer close(primaryDone)
		for {
			c, err := primaryLn.Accept()
			if err != nil {
				return
			}
			primaryHits.Add(1)
			go func(conn net.Conn) {
				defer conn.Close()
				var h map[string]any
				if proto.ReadFrame(conn, &h) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{
					OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "primary-py", DomainID: "test", Challenge: "00112233",
				})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				if dropPrimary.Load() {
					// Consume the full request before losing its answer.
					return
				}
				_ = proto.WriteFrame(conn, proto.Response{
					OK:     true,
					Stderr: "HOLD: unread row on primary\n",
					Exit:   &exit2,
				})
			}(c)
		}
	}()
	defer func() {
		primaryLn.Close()
		<-primaryDone
	}()

	startNativeRefuser := func(name string, resp *proto.Response) (string, *atomic.Int32, func()) {
		sockPath := filepath.Join(filepath.Dir(primarySock), name)
		ln, err := net.Listen("unix", sockPath)
		if err != nil {
			t.Fatalf("listen %s: %v", name, err)
		}
		var hits atomic.Int32
		done := make(chan struct{})
		go func() {
			defer close(done)
			for {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				hits.Add(1)
				go func(conn net.Conn) {
					defer conn.Close()
					var h map[string]any
					if proto.ReadFrame(conn, &h) != nil {
						return
					}
					_ = proto.WriteFrame(conn, proto.HelloAck{
						OK: true, MinProto: proto.Version, MaxProto: proto.Version,
						Server: "native-rs", DomainID: "test", Challenge: "00112233",
					})
					var r map[string]any
					if proto.ReadFrame(conn, &r) != nil {
						return
					}
					if resp != nil {
						_ = proto.WriteFrame(conn, *resp)
					}
				}(c)
			}
		}()
		return sockPath, &hits, func() {
			ln.Close()
			<-done
		}
	}

	stopStdin := `{"hook_event_name":"Stop"}`
	setRouteWords(t, primarySock, "ops", "hook")
	setRouteWords(t, primarySock, "events", "Stop")

	// 1. op_not_native from native socket -> retries primarySock, exits 2 holding unread row.
	opNotNativeSock, hits1, stop1 := startNativeRefuser("op-not-native.sock", &proto.Response{
		OK:     false,
		Error:  "op_not_native",
		Detail: "hook event 'Stop' not natively enabled",
	})
	defer stop1()
	t.Setenv(sock.EnvNativeSock, opNotNativeSock)
	_, errOut1, rc1 := runCLI(t, stopStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if rc1 != 2 || errOut1 != "HOLD: unread row on primary\n" {
		t.Fatalf("op_not_native fallback failed: rc=%d stderr=%q", rc1, errOut1)
	}
	if hits1.Load() != 1 || primaryHits.Load() != 1 {
		t.Fatalf("hits native=%d primary=%d, want 1/1", hits1.Load(), primaryHits.Load())
	}

	// 2. hook_unavailable with detail not_moved:* -> retries primarySock, exits 2 holding unread row.
	notMovedSock, hits2, stop2 := startNativeRefuser("not-moved.sock", &proto.Response{
		OK:     false,
		Error:  "hook_unavailable",
		Detail: "not_moved:stop-clean.native",
	})
	defer stop2()
	t.Setenv(sock.EnvNativeSock, notMovedSock)
	_, errOut2, rc2 := runCLI(t, stopStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if rc2 != 2 || errOut2 != "HOLD: unread row on primary\n" {
		t.Fatalf("not_moved fallback failed: rc=%d stderr=%q", rc2, errOut2)
	}
	if hits2.Load() != 1 || primaryHits.Load() != 2 {
		t.Fatalf("hits native=%d primary=%d, want 1/2", hits2.Load(), primaryHits.Load())
	}

	// 3. hook_unavailable WITHOUT not_moved: prefix -> MUST NOT fall back to primarySock.
	otherUnavailSock, hits3, stop3 := startNativeRefuser("other-unavail.sock", &proto.Response{
		OK:     false,
		Error:  "hook_unavailable",
		Detail: "queue_full",
	})
	defer stop3()
	t.Setenv(sock.EnvNativeSock, otherUnavailSock)
	_, _, _ = runCLI(t, stopStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if hits3.Load() != 1 || primaryHits.Load() != 2 {
		t.Fatalf("non-not_moved hook_unavailable must not fall back: native=%d primary=%d, want 1/2", hits3.Load(), primaryHits.Load())
	}

	// 4. The native server reads the whole request, then drops before answering.
	// Its claim may already be durable: the call must be an error and must never
	// hand that raw hook payload to the Python wrapper behind `--`.
	eofSock, hits4, stop4 := startNativeRefuser("eof.sock", nil)
	defer stop4()
	t.Setenv(sock.EnvNativeSock, eofSock)
	wrapper := filepath.Join(state, "python-wrapper")
	wrapperInput := filepath.Join(state, "python-wrapper-input")
	if err := os.WriteFile(wrapper, []byte("#!/bin/sh\ncat >"+wrapperInput+"\nexit 7\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	out4, errOut4, rc4 := runCLI(t, stopStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000",
		"--", wrapper, "gate")
	// Owner 12-02 (P0 arrest: "a hook may deny only by a rule's own decision; an infrastructure failure never denies the
	// agent's call"): a lost native answer goes on unread, exit 0 (it was exit 1, a "hook error" on the seat), counted
	// transport_failed (it was call_failed); the Python wrapper still never runs.
	if rc4 != 0 || out4 != "" || !isUnread("Stop", out4, errOut4, rc4) {
		t.Fatalf("post-send EOF must be the unread answer, exit 0: rc=%d stdout=%q stderr=%q", rc4, out4, errOut4)
	}
	if _, err := os.Stat(wrapperInput); !os.IsNotExist(err) {
		t.Fatalf("a request already sent reached the Python wrapper; stat err=%v", err)
	}
	if hits4.Load() != 1 || primaryHits.Load() != 2 {
		t.Fatalf("post-send EOF must not fall back: native=%d primary=%d, want 1/2", hits4.Load(), primaryHits.Load())
	}
	// The earlier untyped refusal was one unread row; this drop adds one transport failure (owner 12-02, above).
	if rows := counterRows(t, state); len(rows) != 2 || rows[0]["why"] != "hook_unavailable" || rows[1]["why"] != "transport_failed" {
		t.Fatalf("the post-send failure must be counted once: %v", rows)
	}

	// 5. A typed zero-effect refusal on native permits the primary retry,
	// but a dropped answer after that primary request still forbids replay.
	t.Setenv(sock.EnvNativeSock, notMovedSock)
	dropPrimary.Store(true)
	out5, errOut5, rc5 := runCLI(t, stopStdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000",
		"--", wrapper, "gate")
	// Owner 12-02 (P0 arrest: "a hook may deny only by a rule's own decision; an infrastructure failure never denies the
	// agent's call"): a lost native answer goes on unread, exit 0 (it was exit 1, a "hook error" on the seat), counted
	// transport_failed (it was call_failed); the Python wrapper still never runs.
	if rc5 != 0 || out5 != "" || !isUnread("Stop", out5, errOut5, rc5) {
		t.Fatalf("post-send EOF on guarded primary retry must be the unread answer, exit 0: rc=%d stdout=%q stderr=%q", rc5, out5, errOut5)
	}
	if _, err := os.Stat(wrapperInput); !os.IsNotExist(err) {
		t.Fatalf("the guarded primary retry reached the Python wrapper; stat err=%v", err)
	}
	if hits2.Load() != 2 || primaryHits.Load() != 3 {
		t.Fatalf("typed refusal then primary drop: native=%d primary=%d, want 2/3", hits2.Load(), primaryHits.Load())
	}
	if rows := counterRows(t, state); len(rows) != 3 || rows[1]["why"] != "transport_failed" || rows[2]["why"] != "transport_failed" {
		t.Fatalf("both post-send failures must be counted once: %v", rows)
	}
}

func TestHookCLIMintsAndCarriesAttemptAcrossRetry(t *testing.T) {
	dir, err := os.MkdirTemp("", "hook-att-")
	if err != nil {
		t.Fatalf("MkdirTemp: %v", err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })

	primarySock := filepath.Join(dir, "fleetd.sock")
	nativeSock := filepath.Join(dir, "fleetd-native.sock")
	nativeAttempts := make(chan string, 4)
	primaryAttempts := make(chan string, 4)

	serve := func(sockPath string, ch chan string, resp proto.Response) func() {
		ln, err := net.Listen("unix", sockPath)
		if err != nil {
			t.Fatalf("listen %s: %v", sockPath, err)
		}
		done := make(chan struct{})
		go func() {
			defer close(done)
			for {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				go func(conn net.Conn) {
					defer conn.Close()
					var h map[string]any
					if proto.ReadFrame(conn, &h) != nil {
						return
					}
					_ = proto.WriteFrame(conn, proto.HelloAck{
						OK: true, MinProto: proto.Version, MaxProto: proto.Version, Server: "mock",
					})
					var req map[string]any
					if proto.ReadFrame(conn, &req) != nil {
						return
					}
					att, _ := req["attempt"].(string)
					ch <- att
					_ = proto.WriteFrame(conn, resp)
				}(c)
			}
		}()
		return func() { ln.Close(); <-done }
	}

	stopPrimary := serve(primarySock, primaryAttempts, proto.Response{OK: true, Action: ""})
	defer stopPrimary()
	stopNative := serve(nativeSock, nativeAttempts, proto.Response{
		OK: false, Error: "hook_unavailable", Detail: "not_moved:test",
	})
	defer stopNative()

	t.Setenv(sock.EnvNativeSock, nativeSock)
	setRouteWords(t, primarySock, "ops", "hook")
	setRouteWords(t, primarySock, "events", "SessionStart")

	readAttempt := func(ch chan string, label string) string {
		select {
		case v := <-ch:
			return v
		case <-time.After(3 * time.Second):
			t.Fatalf("timed out waiting for %s attempt", label)
			return ""
		}
	}

	stdin := `{"hook_event_name":"SessionStart","session_id":"sess-1","source":"startup"}`
	_, _, rc1 := runCLI(t, stdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if rc1 != 0 {
		t.Fatalf("first hook call rc=%d, want 0", rc1)
	}
	n1, p1 := readAttempt(nativeAttempts, "native-1"), readAttempt(primaryAttempts, "primary-1")
	if n1 == "" || n1 != p1 {
		t.Fatalf("expected non-empty identical attempt across native and primary retry, got native=%q primary=%q", n1, p1)
	}

	_, _, rc2 := runCLI(t, stdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
	if rc2 != 0 {
		t.Fatalf("second hook call rc=%d, want 0", rc2)
	}
	n2, p2 := readAttempt(nativeAttempts, "native-2"), readAttempt(primaryAttempts, "primary-2")
	if n2 == "" || n2 != p2 || n2 == n1 {
		t.Fatalf("separate hook invocation must mint a distinct attempt id carried on retry: first=%q second=%q/%q", n1, n2, p2)
	}
}

// An older front refuses the hook's `attempt` field (unsupported_field) before any rung runs. A connection carries
// exactly one request (sock.Client.Call), so the client asks once more WITHOUT the field on a fresh dial of the same
// front; reusing the refused connection would turn every hook of a mixed-version window into a call_failed miss.
func TestHookCLIDropsAttemptOnAFreshDialForAnOlderFront(t *testing.T) {
	oldFront := func(t *testing.T, sockPath, label string, seen *[]bool, mu chan struct{}) func() {
		ln, err := net.Listen("unix", sockPath)
		if err != nil {
			t.Fatalf("listen %s: %v", sockPath, err)
		}
		done := make(chan struct{})
		go func() {
			defer close(done)
			for {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				go func(conn net.Conn) {
					defer conn.Close()
					var h map[string]any
					if proto.ReadFrame(conn, &h) != nil {
						return
					}
					_ = proto.WriteFrame(conn, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version, Server: "old"})
					var req map[string]any
					if proto.ReadFrame(conn, &req) != nil {
						return
					}
					_, has := req["attempt"]
					mu <- struct{}{}
					*seen = append(*seen, has)
					<-mu
					if has {
						_ = proto.WriteFrame(conn, proto.Response{OK: false, Error: "unsupported_field"})
						return
					}
					_ = proto.WriteFrame(conn, proto.Response{OK: true, Action: label})
				}(c)
			}
		}()
		return func() { ln.Close(); <-done }
	}
	stdin := `{"hook_event_name":"SessionStart","session_id":"sess-old","source":"startup"}`
	for _, native := range []bool{false, true} {
		dir, err := os.MkdirTemp("", "hook-old-")
		if err != nil {
			t.Fatalf("MkdirTemp: %v", err)
		}
		t.Cleanup(func() { os.RemoveAll(dir) })
		primarySock := filepath.Join(dir, "fleetd.sock")
		nativeSock := filepath.Join(dir, "fleetd-native.sock")
		mu := make(chan struct{}, 1)
		var seenPrimary, seenNative []bool
		defer oldFront(t, primarySock, "primary-answer", &seenPrimary, mu)()
		want, seen := "primary-answer", &seenPrimary
		t.Setenv(sock.EnvNativeSock, nativeSock)
		if native {
			defer oldFront(t, nativeSock, "native-answer", &seenNative, mu)()
			setRouteWords(t, primarySock, "ops", "hook")
			setRouteWords(t, primarySock, "events", "SessionStart")
			want, seen = "native-answer", &seenNative
		}
		out, errOut, rc := runCLI(t, stdin, "hook", "--sock", primarySock, "--timeout", "2000", "--hello", "1000")
		if rc != 0 || out != want {
			t.Fatalf("native=%v: rc=%d stdout=%q stderr=%q, want rc=0 stdout=%q", native, rc, out, errOut, want)
		}
		if len(*seen) != 2 || !(*seen)[0] || (*seen)[1] {
			t.Fatalf("native=%v: want one refused request with attempt then one without, got %v", native, *seen)
		}
	}
}

func TestHookCLIRedialsNativeWithSameAttemptAfterClaimCommitDrop(t *testing.T) {
	dir, err := os.MkdirTemp("", "hook-redial-")
	if err != nil {
		t.Fatalf("MkdirTemp: %v", err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })

	primarySock := filepath.Join(dir, "fleetd.sock")
	nativeSock := filepath.Join(dir, "fleetd-native.sock")

	// Primary must NEVER be hit when native drops after receiving a claim-bearing request.
	primaryLn, err := net.Listen("unix", primarySock)
	if err != nil {
		t.Fatalf("listen primary: %v", err)
	}
	var primaryHits atomic.Int32
	primaryDone := make(chan struct{})
	go func() {
		defer close(primaryDone)
		for {
			c, err := primaryLn.Accept()
			if err != nil {
				return
			}
			primaryHits.Add(1)
			c.Close()
		}
	}()
	defer func() { primaryLn.Close(); <-primaryDone }()

	const committedNote = "[fleet] interrupted by fleet, NOT by the user\n"
	committed := make(map[string]string)
	var commits, resumes atomic.Int32
	attempts := make(chan string, 4)

	// Phase 1 native server: reads SessionStart + attempt, commits the note, then crashes (EOF + unlink).
	ln1, err := net.Listen("unix", nativeSock)
	if err != nil {
		t.Fatalf("listen native phase 1: %v", err)
	}
	restarted := make(chan func(), 1)
	go func() {
		c, err := ln1.Accept()
		if err != nil {
			ln1.Close()
			return
		}
		var h map[string]any
		_ = proto.ReadFrame(c, &h)
		_ = proto.WriteFrame(c, proto.HelloAck{
			OK: true, MinProto: proto.Version, MaxProto: proto.Version, Server: "native-1",
		})
		var req map[string]any
		_ = proto.ReadFrame(c, &req)
		att, _ := req["attempt"].(string)
		attempts <- att
		// Commit the claim durably, then die before writing the reply.
		committed[att] = committedNote
		commits.Add(1)
		c.Close()
		ln1.Close()
		_ = os.Remove(nativeSock)

		// Simulate native front restart after 120ms.
		time.Sleep(120 * time.Millisecond)
		ln2, err := net.Listen("unix", nativeSock)
		if err != nil {
			return
		}
		done2 := make(chan struct{})
		go func() {
			defer close(done2)
			for {
				c2, err := ln2.Accept()
				if err != nil {
					return
				}
				go func(conn net.Conn) {
					defer conn.Close()
					var h2 map[string]any
					if proto.ReadFrame(conn, &h2) != nil {
						return
					}
					_ = proto.WriteFrame(conn, proto.HelloAck{
						OK: true, MinProto: proto.Version, MaxProto: proto.Version, Server: "native-2",
					})
					var req2 map[string]any
					if proto.ReadFrame(conn, &req2) != nil {
						return
					}
					att2, _ := req2["attempt"].(string)
					attempts <- att2
					if note, ok := committed[att2]; ok {
						resumes.Add(1)
						_ = proto.WriteFrame(conn, proto.Response{OK: true, Action: note})
						return
					}
					_ = proto.WriteFrame(conn, proto.Response{OK: true, Action: ""})
				}(c2)
			}
		}()
		restarted <- func() { ln2.Close(); <-done2 }
	}()

	t.Setenv(sock.EnvNativeSock, nativeSock)
	setRouteWords(t, primarySock, "ops", "hook")
	setRouteWords(t, primarySock, "events", "SessionStart")

	stdin := `{"hook_event_name":"SessionStart","session_id":"sess-crash","source":"startup"}`
	out, errOut, rc := runCLI(t, stdin, "hook", "--sock", primarySock, "--timeout", "3000", "--hello", "1000")
	select {
	case stop2 := <-restarted:
		defer stop2()
	default:
	}
	if rc != 0 || out != committedNote {
		t.Fatalf("expected resumed committed note on redial: rc=%d out=%q err=%q", rc, out, errOut)
	}
	if commits.Load() != 1 || resumes.Load() != 1 {
		t.Fatalf("expected 1 commit and 1 resume, got commits=%d resumes=%d", commits.Load(), resumes.Load())
	}
	if primaryHits.Load() != 0 {
		t.Fatalf("primary must never be hit on claim-bearing native drop, got %d hits", primaryHits.Load())
	}
	a1, a2 := <-attempts, <-attempts
	if a1 == "" || a1 != a2 {
		t.Fatalf("redial must carry identical non-empty attempt id: first=%q second=%q", a1, a2)
	}
}

// setRouteWords is what t.Setenv(FLEET_NATIVE_OPS|FLEET_NATIVE_HOOK_EVENTS, csv) was before the route went live
// (client/internal/sock/native.go liveRoute): it republishes the route file beside primarySock with `field` ("ops" or
// "events") set to csv's words, every seat a pilot, and names this caller a seat.
var routeWords = map[string]map[string][]string{}
var routeGeneration int

func setRouteWords(t *testing.T, primarySock, field, csv string) {
	t.Helper()
	t.Setenv(sock.EnvSeatName, "test-seat")
	dir := filepath.Dir(primarySock)
	words := routeWords[dir]
	if words == nil {
		words = map[string][]string{"ops": {}, "events": {}}
		routeWords[dir] = words
		t.Cleanup(func() { delete(routeWords, dir) })
	}
	list := []string{}
	for _, w := range strings.Split(csv, ",") {
		if w = strings.TrimSpace(w); w != "" {
			list = append(list, w)
		}
	}
	words[field] = list
	routeGeneration++
	data, err := json.Marshal(map[string]any{"format": sock.NativeRouteFormat, "generation": routeGeneration, "pilots": "*",
		"ops": words["ops"], "events": words["events"]})
	if err != nil {
		t.Fatal(err)
	}
	tmp := filepath.Join(dir, "."+sock.NativeRouteFile+".tmp")
	if err := os.WriteFile(tmp, data, 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.Rename(tmp, filepath.Join(dir, sock.NativeRouteFile)); err != nil {
		t.Fatal(err)
	}
}

// THE 12-02 ARREST (owner present: "how are we creating hooks that are so completely restrictive that agents cant even
// do normal work?"): fleetc's read from the Rust native socket timed out ("native call attempted; Python wrapper
// suppressed: ... fleetd-native.sock: i/o timeout") and the client exited 1, a "PreToolUse:Bash hook error" on the
// seat. A hook denies only by a rule's own decision; a front that took the call and never answered is fleet's state
// unread. A fake native socket that accepts, says hello, reads the PreToolUse and never answers: the call exits 0
// inside the caller's patience with nothing on stdout, one stderr line, no Python wrapper started, and one
// transport_failed row naming the event, seat, tool and wait.
func TestNativeTransportFailureNeverDenies(t *testing.T) {
	state, err := os.MkdirTemp("", "tf-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	primarySock := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(primarySock), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	var primaryHits atomic.Int32
	primaryLn, err := net.Listen("unix", primarySock)
	if err != nil {
		t.Fatal(err)
	}
	go func() {
		for {
			c, err := primaryLn.Accept()
			if err != nil {
				return
			}
			primaryHits.Add(1)
			c.Close()
		}
	}()
	defer primaryLn.Close()
	nativeSock := filepath.Join(state, "run", "fleetd-native.sock")
	nativeLn, err := net.Listen("unix", nativeSock)
	if err != nil {
		t.Fatal(err)
	}
	release := make(chan struct{})
	defer close(release)
	go func() {
		for {
			c, err := nativeLn.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				var h map[string]any
				if proto.ReadFrame(conn, &h) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "native-rs", DomainID: "test", Challenge: "00112233"})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				<-release // accepted the call and never answers
			}(c)
		}
	}()
	defer nativeLn.Close()
	t.Setenv(sock.EnvNativeSock, nativeSock)
	setRouteWords(t, primarySock, "ops", "hook")
	setRouteWords(t, primarySock, "events", "PreToolUse")
	wrapper := filepath.Join(state, "python-wrapper")
	wrapperInput := filepath.Join(state, "python-wrapper-input")
	if err := os.WriteFile(wrapper, []byte("#!/bin/sh\ncat >"+wrapperInput+"\nexit 2\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	gate := `{"hook_event_name":"PreToolUse","session_id":"s1","tool_name":"Bash","tool_use_id":"toolu_1","tool_input":{"command":"ls"}}`
	for _, tail := range [][]string{nil, {"--", wrapper, "gate"}} {
		os.Remove(filepath.Join(state, "hooks-unanswered.jsonl"))
		args := append([]string{"hook", "--sock", primarySock, "--timeout", "800", "--hello", "500"}, tail...)
		began := time.Now()
		out, errOut, rc := runCLI(t, gate, args...)
		took := time.Since(began)
		if !isUnread("PreToolUse", out, errOut, rc) {
			t.Fatalf("tail=%v: a native front that never answers denied the call: rc=%d stdout=%q stderr=%q", tail, rc, out, errOut)
		}
		if took > 3*time.Second {
			t.Fatalf("tail=%v: let through after %v against an 800 ms patience", tail, took)
		}
		if _, err := os.Stat(wrapperInput); !os.IsNotExist(err) {
			t.Fatalf("tail=%v: a native request already sent reached the Python wrapper; stat err=%v", tail, err)
		}
		rows := counterRows(t, state)
		if len(rows) != 1 || rows[0]["event"] != "PreToolUse" || rows[0]["why"] != "transport_failed" ||
			rows[0]["seat"] == nil || rows[0]["tool"] != "Bash" ||
			!strings.Contains(fmt.Sprint(rows[0]["detail"]), "i/o timeout") {
			t.Fatalf("tail=%v: want one PreToolUse transport_failed row with seat, tool and the transport's words: %v", tail, rows)
		}
	}
	if primaryHits.Load() != 0 {
		t.Fatalf("a native call already sent was handed to the Python front %d times", primaryHits.Load())
	}
}

// THE RESTART GAP (meld-1796150478 row 18fa05a81b97): while the Python front restarts, the Rust front answers a call only
// Python can answer with hook_unavailable front_unready:<why>. That is no answer to run the call on: fleetc asks the
// native socket again inside its --timeout, and once the front can take the deferral (not_moved) the primary takes it.
// Past the bound the call is unread, counted with the wait, never let through at once. THE TOOTH: before, the first
// front_unready was the unread answer, at once, and the primary never saw the call.
func TestHookWaitsOutAFrontRestartInsteadOfRunningTheCallUnchecked(t *testing.T) {
	state, err := os.MkdirTemp("", "fu-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	primarySock := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(primarySock), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_HOOK_UNREADY_STEP_MS", "50") // unreadyStepEnv, spelled out so the test builds on a client without it
	listen := func(path string, answer func(n int32) proto.Response) (*atomic.Int32, func()) {
		ln, err := net.Listen("unix", path)
		if err != nil {
			t.Fatalf("listen %s: %v", path, err)
		}
		var hits atomic.Int32
		done := make(chan struct{})
		go func() {
			defer close(done)
			for {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				go func(conn net.Conn) {
					defer conn.Close()
					var h map[string]any
					if proto.ReadFrame(conn, &h) != nil {
						return
					}
					_ = proto.WriteFrame(conn, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version,
						Server: "mock", DomainID: "test", Challenge: "00112233"})
					var r map[string]any
					if proto.ReadFrame(conn, &r) != nil {
						return
					}
					_ = proto.WriteFrame(conn, answer(hits.Add(1)))
				}(c)
			}
		}()
		return &hits, func() { ln.Close(); <-done }
	}
	primaryHits, stopPrimary := listen(primarySock, func(int32) proto.Response {
		return proto.Response{OK: true, Action: "python answered"}
	})
	defer stopPrimary()
	unready := proto.Response{OK: false, Error: "hook_unavailable",
		Detail: "front_unready:starting: the Python front cannot take this call's deferral (hook_unavailable not_moved:owed-asks.gaps); it runs unchecked"}
	// The front comes back on the native socket's fourth ask: three front_unready, then the hand-back.
	var restartAt atomic.Int32
	restartAt.Store(4)
	nativeHits, stopNative := listen(filepath.Join(state, "run", "fleetd-native.sock"), func(n int32) proto.Response {
		if n < restartAt.Load() {
			return unready
		}
		return proto.Response{OK: false, Error: "hook_unavailable", Detail: "not_moved:owed-asks.gaps"}
	})
	defer stopNative()
	setRouteWords(t, primarySock, "ops", "hook")
	setRouteWords(t, primarySock, "events", "PostToolUse,UserPromptSubmit")

	for i, stdin := range []string{
		`{"hook_event_name":"PostToolUse","session_id":"s1","tool_name":"Bash","tool_use_id":"toolu_1","tool_input":{"command":"ls"}}`,
		`{"hook_event_name":"UserPromptSubmit","session_id":"s1","prompt":"go on"}`,
	} {
		nativeHits.Store(0)
		out, errOut, rc := runCLI(t, stdin, "hook", "--sock", primarySock, "--timeout", "4000", "--hello", "1000")
		if rc != 0 || out != "python answered" {
			t.Fatalf("call %d: rc=%d stdout=%q stderr=%q; want the Python front's answer once it came back", i, rc, out, errOut)
		}
		if nativeHits.Load() != 4 || primaryHits.Load() != int32(i+1) {
			t.Fatalf("call %d: native asked %d times, primary %d; want 4 and %d", i, nativeHits.Load(), primaryHits.Load(), i+1)
		}
		if !strings.Contains(errOut, "waiting for the Python front's restart") {
			t.Fatalf("call %d: the wait is not said: %q", i, errOut)
		}
	}
	if _, err := os.Stat(filepath.Join(state, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("a call the front came back for was counted unanswered: %v", counterRows(t, state))
	}

	// The front never comes back inside the caller's patience: the call waits it out, then is unread, counted with the
	// wait, and the primary never sees it.
	restartAt.Store(1 << 30)
	began := time.Now()
	out, errOut, rc := runCLI(t, `{"hook_event_name":"PostToolUse","session_id":"s1","tool_name":"Bash","tool_use_id":"toolu_2","tool_input":{"command":"ls"}}`,
		"hook", "--sock", primarySock, "--timeout", "800", "--hello", "500")
	took := time.Since(began)
	if rc != 0 || out != "" || !strings.Contains(errOut, "fleet state unread") {
		t.Fatalf("past the bound: rc=%d stdout=%q stderr=%q; want the unread line", rc, out, errOut)
	}
	if took < 600*time.Millisecond {
		t.Fatalf("past the bound: unread after %v; the call was let through at once", took)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "hook_unavailable" {
		t.Fatalf("past the bound: want one hook_unavailable row, got %v", rows)
	}
	detail, _ := rows[0]["detail"].(string)
	if !strings.HasPrefix(detail, "front_unready:starting") || !strings.Contains(detail, "waited") {
		t.Fatalf("past the bound: the row does not say it waited for the front: %q", detail)
	}
	if primaryHits.Load() != 2 {
		t.Fatalf("past the bound: the primary saw the call (%d)", primaryHits.Load())
	}
}

// NO REFUSAL IS SILENT (meta 12-02: PreToolUse calls denied as "hook error", nothing in hooks-unanswered.jsonl). A gate
// handed back to a Python front that never answers inside the caller's patience is counted with its event, its reason
// and how long it waited; and a call the caller stops first (the harness's own hook timeout signals the client) is
// counted too. THE TOOTH: rows carried no wait, and a signalled client died with no row at all.
func TestEveryCallWithNoAnswerIsCountedWithItsWait(t *testing.T) {
	state, err := os.MkdirTemp("", "nr-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	primarySock := filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(primarySock), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[],"undecided":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	serve := func(path string, answer *proto.Response) func() {
		ln, err := net.Listen("unix", path)
		if err != nil {
			t.Fatalf("listen %s: %v", path, err)
		}
		done := make(chan struct{})
		go func() {
			defer close(done)
			for {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				go func(conn net.Conn) {
					defer conn.Close()
					var h map[string]any
					if proto.ReadFrame(conn, &h) != nil {
						return
					}
					_ = proto.WriteFrame(conn, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version,
						Server: "mock", DomainID: "test", Challenge: "00112233"})
					var r map[string]any
					if proto.ReadFrame(conn, &r) != nil {
						return
					}
					if answer == nil {
						time.Sleep(10 * time.Second) // a front that never answers inside the caller's patience
						return
					}
					_ = proto.WriteFrame(conn, *answer)
				}(c)
			}
		}()
		return func() { ln.Close(); <-done }
	}
	defer serve(primarySock, nil)()
	defer serve(filepath.Join(state, "run", "fleetd-native.sock"),
		&proto.Response{OK: false, Error: "hook_unavailable", Detail: "not_moved:hub-cost.pretool_hub"})()
	setRouteWords(t, primarySock, "ops", "hook")
	setRouteWords(t, primarySock, "events", "PreToolUse")
	gate := `{"hook_event_name":"PreToolUse","session_id":"s1","tool_name":"Bash","tool_use_id":"toolu_1","tool_input":{"command":"ls"}}`

	// The gate handed back, and the front past the caller's patience.
	_, errOut, rc := runCLI(t, gate, "hook", "--sock", primarySock, "--timeout", "700", "--hello", "500")
	rows := counterRows(t, state)
	// A front that took the call and never answered is counted transport_failed (TestNativeTransportFailureNeverDenies).
	if rc == 2 || len(rows) != 1 || rows[0]["event"] != "PreToolUse" || rows[0]["why"] != "transport_failed" {
		t.Fatalf("a gate past the caller's patience: rc=%d stderr=%q rows=%v; want one PreToolUse transport_failed row", rc, errOut, rows)
	}
	if ms, ok := rows[0]["waited_ms"].(float64); !ok || ms < 600 {
		t.Fatalf("the row does not say the call waited the bound out: %v", rows[0])
	}

	// The caller stops the call before it ends.
	cmd := exec.Command(os.Args[0], "-test.run=TestHelperProcess", "--", "hook", "--sock", primarySock, "--timeout", "8000", "--hello", "500")
	cmd.Env = append(os.Environ(), "FLEETC_HELPER=1")
	cmd.Stdin = strings.NewReader(gate)
	var stderr bytes.Buffer
	cmd.Stderr = &stderr
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	time.Sleep(500 * time.Millisecond)
	_ = cmd.Process.Signal(syscall.SIGTERM)
	_ = cmd.Wait()
	rows = counterRows(t, state)
	if len(rows) != 2 || rows[1]["event"] != "PreToolUse" || rows[1]["why"] != "killed" {
		t.Fatalf("a signalled call left no row: stderr=%q rows=%v", stderr.String(), rows)
	}
	if ms, ok := rows[1]["waited_ms"].(float64); !ok || ms < 400 {
		t.Fatalf("the killed row does not say how long the call waited: %v", rows[1])
	}
}
