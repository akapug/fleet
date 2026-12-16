package sock

import (
	"encoding/json"
	"net"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// startAnsweringServer is a Wire v1.1 socket that answers every request with
// refuse (ok:false, that code) when refuse is set, else ok with its tag.
func startAnsweringServer(t *testing.T, sockPath, tag, refuse string) *atomic.Int32 {
	t.Helper()
	ln, err := net.Listen("unix", sockPath)
	if err != nil {
		t.Fatalf("listen %s: %v", sockPath, err)
	}
	var hits atomic.Int32
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if proto.ReadFrame(c, &hello) != nil {
					return
				}
				ack := proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "mock-" + tag, DomainID: "mock-domain", Challenge: "0011223344556677"}
				if proto.WriteFrame(c, ack) != nil {
					return
				}
				var req map[string]any
				if proto.ReadFrame(c, &req) != nil {
					return
				}
				hits.Add(1)
				if refuse != "" {
					_ = proto.WriteFrame(c, proto.Response{OK: false, Error: refuse})
					return
				}
				data, _ := json.Marshal(map[string]any{"served_by": tag})
				_ = proto.WriteFrame(c, proto.Response{OK: true, Data: data})
			}(conn)
		}
	}()
	t.Cleanup(func() { ln.Close(); <-done })
	return &hits
}

// A native refusal that decides nothing about the caller is asked again of the
// Python front, once; a native verdict is the answer. The guard of phase 2 AUTH:
// an unreadable key or an unplaced seat defers to Python, never allows, and
// never stands as the native front's own refusal.
func TestCallOrDeferAsksPythonWhenNativeCannotPlaceTheCaller(t *testing.T) {
	const timeout = 2 * time.Second
	cases := []struct {
		native      string
		wantPrimary bool
	}{
		{"identity_snapshot_unconfirmed", true},
		{"identity_snapshot_stale", true},
		{"authentication_required", true},
		{"op_not_native", true},
		// A native handler that panicked: a read answers op_not_native (fleetd-core
		// panic_answer), anything else internal_error, which may have written.
		{"internal_error", false},
		{"not_your_lane", false},
		{"invalid_request", false},
		{"", false},
	}
	for _, tc := range cases {
		name := tc.native
		if name == "" {
			name = "native_ok"
		}
		t.Run(name, func(t *testing.T) {
			dir := shortTempDir(t)
			primarySock := filepath.Join(dir, "fleetd.sock")
			nativeSock := filepath.Join(dir, "fleetd-native.sock")
			primaryHits := startAnsweringServer(t, primarySock, "primary", "")
			nativeHits := startAnsweringServer(t, nativeSock, "native", tc.native)
			setRouteWords(t, primarySock, "ops", "session.whoami")

			c, err := DialKeyForOp(primarySock, "session.whoami", timeout, nil)
			if err != nil {
				t.Fatalf("DialKeyForOp: %v", err)
			}
			defer c.Close()
			if !c.IsNative() {
				t.Fatalf("dialed %q, want the native socket", c.Path())
			}
			resp, err := c.CallOrDefer(primarySock, proto.Request{Op: "session.whoami"}, timeout, nil)
			if err != nil {
				t.Fatalf("CallOrDefer: %v", err)
			}
			if nativeHits.Load() != 1 {
				t.Fatalf("native asked %d times, want 1", nativeHits.Load())
			}
			if tc.wantPrimary {
				if primaryHits.Load() != 1 {
					t.Fatalf("primary asked %d times after native %s, want 1", primaryHits.Load(), tc.native)
				}
				if got := dataObject(t, resp); got["served_by"] != "primary" {
					t.Fatalf("served_by=%v, want primary", got["served_by"])
				}
				return
			}
			if primaryHits.Load() != 0 {
				t.Fatalf("primary asked %d times after native %q, want 0: a native verdict is the answer", primaryHits.Load(), tc.native)
			}
			if tc.native != "" && resp.Error != tc.native {
				t.Fatalf("answer %+v, want the native refusal %s", resp, tc.native)
			}
		})
	}
}

// A refusal from the primary socket itself is never asked twice.
func TestCallOrDeferNeverRetriesThePrimary(t *testing.T) {
	const timeout = 2 * time.Second
	dir := shortTempDir(t)
	primarySock := filepath.Join(dir, "fleetd.sock")
	primaryHits := startAnsweringServer(t, primarySock, "primary", "authentication_required")
	setRouteWords(t, primarySock, "ops", "")

	c, err := DialKeyForOp(primarySock, "session.whoami", timeout, nil)
	if err != nil {
		t.Fatalf("DialKeyForOp: %v", err)
	}
	defer c.Close()
	resp, err := c.CallOrDefer(primarySock, proto.Request{Op: "session.whoami"}, timeout, nil)
	if err != nil {
		t.Fatalf("CallOrDefer: %v", err)
	}
	if resp.Error != "authentication_required" || primaryHits.Load() != 1 {
		t.Fatalf("answer %+v after %d primary asks, want the primary's own refusal once", resp, primaryHits.Load())
	}
}

// Rollback tooth for the one-list native read generator: a newer client whose
// generated phase1NativeReadOps includes ops an older fleetd-rs does not yet
// mount dials native, receives op_not_native, retries once on Python, and
// returns Python's answer.
func TestRollbackUnregisteredOpAnswersOpNotNativeAndRetriesPython(t *testing.T) {
	const timeout = 2 * time.Second
	for _, op := range []string{"meld.signer", "chat.rows", "registry.read", "identity.stats", "roots.path"} {
		t.Run(op, func(t *testing.T) {
			if !phase1NativeReadOps[op] {
				t.Fatalf("%s missing from generated phase1NativeReadOps", op)
			}
			dir := shortTempDir(t)
			primarySock := filepath.Join(dir, "fleetd.sock")
			nativeSock := filepath.Join(dir, "fleetd-native.sock")
			primaryHits := startAnsweringServer(t, primarySock, "primary", "")
			nativeHits := startAnsweringServer(t, nativeSock, "native", "op_not_native")
			setRouteWords(t, primarySock, "ops", op)

			c, err := DialKeyForOp(primarySock, op, timeout, nil)
			if err != nil {
				t.Fatalf("DialKeyForOp(%s): %v", op, err)
			}
			defer c.Close()
			if !c.IsNative() {
				t.Fatalf("op %s dialed %q, want native socket", op, c.Path())
			}
			resp, err := c.CallOrDefer(primarySock, proto.Request{Op: op}, timeout, nil)
			if err != nil {
				t.Fatalf("CallOrDefer(%s): %v", op, err)
			}
			if nativeHits.Load() != 1 || primaryHits.Load() != 1 {
				t.Fatalf("op %s: native=%d primary=%d, want 1 and 1", op, nativeHits.Load(), primaryHits.Load())
			}
			if got := dataObject(t, resp); got["served_by"] != "primary" {
				t.Fatalf("op %s: served_by=%v, want primary", op, got["served_by"])
			}
		})
	}
}
