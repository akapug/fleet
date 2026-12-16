package main

import (
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

// A write family routed to fleetd-rs before fleetd-rs serves its op: the native socket refuses with op_not_native (nothing
// ran there), and callOp sends the same request once to the primary socket, so Python writes it. A served op stays native.
func TestCallOpRetriesANativeZeroSideEffectRefusalOnThePrimaryOnce(t *testing.T) {
	dir, err := os.MkdirTemp("", "nw-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	keyPath := filepath.Join(dir, "seat.json")
	keyDoc := `{"seed_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` +
		`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",` +
		`"public_key_hex":"335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"}`
	if err := os.WriteFile(keyPath, []byte(keyDoc), 0o600); err != nil {
		t.Fatal(err)
	}
	serve := func(path, tag string, refuse map[string]bool) *atomic.Int32 {
		ln, err := net.Listen("unix", path)
		if err != nil {
			t.Fatalf("listen %s: %v", path, err)
		}
		t.Cleanup(func() { ln.Close() })
		var hits atomic.Int32
		go func() {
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
						Server: tag, DomainID: "test", Challenge: "00112233"})
					var r map[string]any
					if proto.ReadFrame(conn, &r) != nil {
						return
					}
					hits.Add(1)
					op, _ := r["op"].(string)
					if refuse[op] {
						_ = proto.WriteFrame(conn, proto.Response{OK: false, Error: "op_not_native"})
						return
					}
					data, _ := json.Marshal(map[string]any{"served_by": tag})
					_ = proto.WriteFrame(conn, proto.Response{OK: true, Data: data})
				}(c)
			}
		}()
		return &hits
	}
	primarySock := filepath.Join(dir, "fleetd.sock")
	primaryHits := serve(primarySock, "primary", nil)
	nativeHits := serve(filepath.Join(dir, "fleetd-native.sock"), "native", map[string]bool{"chat.post": true})
	route := `{"format":"fleet-native-route/1","generation":1,"pilots":[],"ops":[],"events":[],"write":["chat.post","chat.ack"]}`
	if err := os.WriteFile(filepath.Join(dir, "native-route.json"), []byte(route), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_NATIVE_SOCK", "")
	for _, c := range []struct {
		op, by          string
		native, primary int32
	}{{"chat.post", "primary", 1, 1}, {"chat.ack", "native", 2, 1}, {"chat.read", "primary", 2, 2}} {
		resp, err := callOp(primarySock, keyPath, 2*time.Second, proto.Request{Op: c.op})
		if err != nil || !resp.OK {
			t.Fatalf("%s: callOp = %+v, %v", c.op, resp, err)
		}
		var data map[string]any
		_ = json.Unmarshal(resp.Data, &data)
		if data["served_by"] != c.by || nativeHits.Load() != c.native || primaryHits.Load() != c.primary {
			t.Fatalf("%s: served by %v (want %s), native %d primary %d calls (want %d, %d)", c.op, data["served_by"], c.by,
				nativeHits.Load(), primaryHits.Load(), c.native, c.primary)
		}
	}
}

// BAR 2 (accepted-write-then-lost-reply): when the native socket accepts a
// write op (`events.append`), commits it, and drops the connection before the
// reply frame reaches the client, callOp MUST return a NativePostConnectError,
// NEVER fall back to the primary (Python) socket, and formatOpError MUST say
// loudly that the write was NOT retried and surface the request key so a
// caller can retry idempotently.
func TestBar2AcceptedWriteThenLostReplyNeverFallsBackToPrimary(t *testing.T) {
	dir, err := os.MkdirTemp("", "nw-bar2-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	keyPath := filepath.Join(dir, "seat.json")
	keyDoc := `{"seed_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` +
		`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",` +
		`"public_key_hex":"335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"}`
	if err := os.WriteFile(keyPath, []byte(keyDoc), 0o600); err != nil {
		t.Fatal(err)
	}

	var primaryHits, nativeCommitted atomic.Int32
	seenKeys := make(map[string]int32)
	var dropFirst atomic.Bool
	dropFirst.Store(true)

	primarySock := filepath.Join(dir, "fleetd.sock")
	pln, err := net.Listen("unix", primarySock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { pln.Close() })
	go func() {
		for {
			c, err := pln.Accept()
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
					Server: "primary", DomainID: "test", Challenge: "00112233"})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				primaryHits.Add(1)
				if r["key"] == "req-primary-lost" {
					return // the primary accepted the write, but its reply was lost
				}
				data, _ := json.Marshal(map[string]any{"served_by": "primary"})
				_ = proto.WriteFrame(conn, proto.Response{OK: true, Data: data})
			}(c)
		}
	}()

	nativeSock := filepath.Join(dir, "fleetd-native.sock")
	nln, err := net.Listen("unix", nativeSock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { nln.Close() })
	go func() {
		for {
			c, err := nln.Accept()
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
					Server: "native", DomainID: "test", Challenge: "00112233"})
				var r map[string]any
				if proto.ReadFrame(conn, &r) != nil {
					return
				}
				key, _ := r["key"].(string)
				if key == "req-primary-lost" {
					_ = proto.WriteFrame(conn, proto.Response{OK: false, Error: "op_not_native"})
					return
				}
				seq, dup := seenKeys[key]
				if !dup {
					seq = nativeCommitted.Add(1)
					seenKeys[key] = seq
				}
				if dropFirst.Swap(false) {
					// Committed durably, then connection dies before reply leaves.
					return
				}
				data, _ := json.Marshal(map[string]any{"appended": true, "commit_seq": seq, "key": key})
				_ = proto.WriteFrame(conn, proto.Response{OK: true, Data: data})
			}(c)
		}
	}()

	route := `{"format":"fleet-native-route/1","generation":1,"pilots":[],"ops":[],"events":[],"write":["events.append"]}`
	if err := os.WriteFile(filepath.Join(dir, "native-route.json"), []byte(route), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_NATIVE_SOCK", "")

	req := proto.Request{Op: "events.append", Fields: map[string]any{"text": "bar2-lost-reply", "key": "req-bar2-001"}}
	_, err = callOp(primarySock, keyPath, 2*time.Second, req)
	if err == nil {
		t.Fatal("expected lost-reply error, got nil")
	}
	if !sock.IsNativePostConnect(err) {
		t.Fatalf("expected NativePostConnectError, got %T: %v", err, err)
	}
	if primaryHits.Load() != 0 {
		t.Fatalf("client fell back to primary (%d hits) after native accepted write!", primaryHits.Load())
	}
	if nativeCommitted.Load() != 1 {
		t.Fatalf("native committed %d times, want 1", nativeCommitted.Load())
	}
	loud := formatOpError(req, err)
	for _, want := range []string{"NOT retried on primary", "outcome unknown", "--key req-bar2-001"} {
		if !strings.Contains(loud, want) {
			t.Errorf("formatOpError = %q, missing %q", loud, want)
		}
	}

	// Retry with the same key: hits native and returns the first commit without duplicating.
	resp, err := callOp(primarySock, keyPath, 2*time.Second, req)
	if err != nil || !resp.OK {
		t.Fatalf("idempotent retry failed: resp=%+v err=%v", resp, err)
	}
	if primaryHits.Load() != 0 {
		t.Fatalf("idempotent retry touched primary (%d hits)", primaryHits.Load())
	}
	if nativeCommitted.Load() != 1 {
		t.Fatalf("idempotent retry duplicated write: committed=%d, want 1", nativeCommitted.Load())
	}

	// A prewrite deferral transfers the same key once. If the primary loses its reply,
	// the caller must still see the key; a bare retry would generate another one.
	req = proto.Request{Op: "events.append", Fields: map[string]any{"text": "primary-lost-reply", "key": "req-primary-lost"}}
	_, err = callOp(primarySock, keyPath, 2*time.Second, req)
	if !sock.IsTransportDrop(err) || sock.IsNativePostConnect(err) || primaryHits.Load() != 1 || nativeCommitted.Load() != 1 {
		t.Fatalf("primary lost-reply path: err=%v, primary=%d, native commits=%d", err, primaryHits.Load(), nativeCommitted.Load())
	}
	if loud := formatOpError(req, err); !strings.Contains(loud, "--key req-primary-lost") {
		t.Fatalf("primary lost reply hid the key: %q", loud)
	}
}

func TestEventsAppendAmbiguousRefusalKeepsRetryKey(t *testing.T) {
	req := proto.Request{Op: "events.append", Fields: map[string]any{"key": "req-ambiguous"}}
	for _, code := range []string{"handler_deadline", "backend_outcome_unknown", "invalid_request"} {
		got := formatOpRefusal(req, proto.Response{Error: code})
		if strings.Contains(got, "--key req-ambiguous") != (code != "invalid_request") {
			t.Errorf("%s retry hint: %q", code, got)
		}
	}
	req.Fields["key"] = "not an operation key\n"
	if got := formatOpRefusal(req, proto.Response{Error: "handler_deadline"}); strings.Contains(got, "--key") {
		t.Errorf("invalid key in retry hint: %q", got)
	}
}
