package sock

import (
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// startMockServer spins up a minimal Wire v1.1 Unix socket server for testing
// native-endpoint routing and pre-byte fallback semantics.
func startMockServer(t *testing.T, sockPath string, tag string, refuseOp string) (*atomic.Int32, func()) {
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
			hits.Add(1)
			go func(c net.Conn) {
				defer c.Close()
				var hello map[string]any
				if err := proto.ReadFrame(c, &hello); err != nil {
					return
				}
				ack := proto.HelloAck{
					OK:        true,
					MinProto:  proto.Version,
					MaxProto:  proto.Version,
					Server:    "mock-" + tag,
					DomainID:  "mock-domain",
					Challenge: "0011223344556677",
				}
				if err := proto.WriteFrame(c, ack); err != nil {
					return
				}
				var req map[string]any
				if err := proto.ReadFrame(c, &req); err != nil {
					return
				}
				op, _ := req["op"].(string)
				if refuseOp != "" && op == refuseOp {
					_ = proto.WriteFrame(c, proto.Response{OK: false, Error: "op_not_native"})
					return
				}
				data, _ := json.Marshal(map[string]any{"served_by": tag, "op": op})
				_ = proto.WriteFrame(c, proto.Response{OK: true, Data: data})
			}(conn)
		}
	}()
	return &hits, func() {
		ln.Close()
		<-done
	}
}

// shortTempDir creates a short temp directory so Unix socket paths stay well
// under Linux's 108-byte sockaddr_un.sun_path limit even under deep TMPDIRs.
func shortTempDir(t *testing.T) string {
	t.Helper()
	dir, err := os.MkdirTemp("", "ns-")
	if err != nil {
		t.Fatalf("MkdirTemp: %v", err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	return dir
}

func TestNativeEndpointRouting(t *testing.T) {
	const timeout = 2 * time.Second

	t.Run("native hit via explicit FLEET_NATIVE_SOCK", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		nativeSock := filepath.Join(dir, "custom-native.sock")
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()
		nativeHits, stopNative := startMockServer(t, nativeSock, "native", "")
		defer stopNative()

		t.Setenv(EnvNativeSock, nativeSock)
		setRouteWords(t, primarySock, "ops", "session.whoami, seats.classify")

		c, err := DialForOp(primarySock, "session.whoami", timeout)
		if err != nil {
			t.Fatalf("DialForOp: %v", err)
		}
		defer c.Close()
		if c.Path() != nativeSock {
			t.Fatalf("connected to %q, want native %q", c.Path(), nativeSock)
		}
		resp, err := c.Call(proto.Request{Op: "session.whoami"}, timeout)
		if err != nil {
			t.Fatalf("Call: %v", err)
		}
		got := dataObject(t, resp)
		if got["served_by"] != "native" {
			t.Fatalf("served_by=%v, want native", got["served_by"])
		}
		if nativeHits.Load() != 1 || primaryHits.Load() != 0 {
			t.Fatalf("hits native=%d primary=%d, want 1/0", nativeHits.Load(), primaryHits.Load())
		}
	})

	t.Run("native hit via sibling fleetd-native.sock", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		nativeSock := filepath.Join(dir, defaultNativeSockName)
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()
		nativeHits, stopNative := startMockServer(t, nativeSock, "native-sibling", "")
		defer stopNative()

		t.Setenv(EnvNativeSock, "")
		setRouteWords(t, primarySock, "ops", "session.whoami")

		c, err := DialForOp(primarySock, "session.whoami", timeout)
		if err != nil {
			t.Fatalf("DialForOp: %v", err)
		}
		defer c.Close()
		if c.Path() != nativeSock {
			t.Fatalf("connected to %q, want sibling %q", c.Path(), nativeSock)
		}
		resp, err := c.Call(proto.Request{Op: "session.whoami"}, timeout)
		if err != nil {
			t.Fatalf("Call: %v", err)
		}
		if dataObject(t, resp)["served_by"] != "native-sibling" {
			t.Fatalf("unexpected resp: %s", resp.Data)
		}
		if nativeHits.Load() != 1 || primaryHits.Load() != 0 {
			t.Fatalf("hits native=%d primary=%d, want 1/0", nativeHits.Load(), primaryHits.Load())
		}
	})

	t.Run("absent native socket falls back to primary", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		absentNative := filepath.Join(dir, "does-not-exist.sock")
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()

		t.Setenv(EnvNativeSock, absentNative)
		setRouteWords(t, primarySock, "ops", "session.whoami")

		c, err := DialForOp(primarySock, "session.whoami", timeout)
		if err != nil {
			t.Fatalf("DialForOp fallback: %v", err)
		}
		defer c.Close()
		if c.Path() != primarySock {
			t.Fatalf("connected to %q, want primary %q", c.Path(), primarySock)
		}
		resp, err := c.Call(proto.Request{Op: "session.whoami"}, timeout)
		if err != nil {
			t.Fatalf("Call: %v", err)
		}
		if dataObject(t, resp)["served_by"] != "primary" {
			t.Fatalf("unexpected resp: %s", resp.Data)
		}
		if primaryHits.Load() != 1 {
			t.Fatalf("primary hits=%d, want 1", primaryHits.Load())
		}
	})

	t.Run("refused native socket (ECONNREFUSED) falls back to primary", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		staleNative := filepath.Join(dir, "stale-native.sock")
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()

		ln, err := net.Listen("unix", staleNative)
		if err != nil {
			t.Fatalf("listen stale: %v", err)
		}
		ln.(*net.UnixListener).SetUnlinkOnClose(false)
		ln.Close()
		if _, err := os.Stat(staleNative); err != nil {
			t.Fatalf("stale socket missing: %v", err)
		}

		t.Setenv(EnvNativeSock, staleNative)
		setRouteWords(t, primarySock, "ops", "session.whoami")

		c, err := DialForOp(primarySock, "session.whoami", timeout)
		if err != nil {
			t.Fatalf("DialForOp ECONNREFUSED fallback: %v", err)
		}
		defer c.Close()
		if c.Path() != primarySock {
			t.Fatalf("connected to %q, want primary %q", c.Path(), primarySock)
		}
		resp, err := c.Call(proto.Request{Op: "session.whoami"}, timeout)
		if err != nil {
			t.Fatalf("Call: %v", err)
		}
		if dataObject(t, resp)["served_by"] != "primary" {
			t.Fatalf("unexpected resp: %s", resp.Data)
		}
		if primaryHits.Load() != 1 {
			t.Fatalf("primary hits=%d, want 1", primaryHits.Load())
		}
	})

	t.Run("non-unavailable pre-byte dial error (EPROTOTYPE) does NOT fall back", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		dgramSock := filepath.Join(dir, "wrong-type.sock")
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()

		pc, err := net.ListenPacket("unixgram", dgramSock)
		if err != nil {
			t.Fatalf("listen unixgram: %v", err)
		}
		defer pc.Close()

		t.Setenv(EnvNativeSock, dgramSock)
		setRouteWords(t, primarySock, "ops", "session.whoami")

		c, err := DialForOp(primarySock, "session.whoami", timeout)
		if err == nil {
			c.Close()
			t.Fatal("expected dial error on unixgram socket, got nil")
		}
		if primaryHits.Load() != 0 {
			t.Fatalf("primary hits=%d, want 0 (non-unavailable dial error must not fall back)", primaryHits.Load())
		}
	})

	t.Run("ENOTDIR pre-byte dial error (<regular-file>/native.sock) does NOT fall back", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		notADir := filepath.Join(dir, "not-a-dir")
		if err := os.WriteFile(notADir, []byte("file"), 0o600); err != nil {
			t.Fatal(err)
		}
		badNative := filepath.Join(notADir, "native.sock")
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()

		t.Setenv(EnvNativeSock, badNative)
		setRouteWords(t, primarySock, "ops", "session.whoami")

		c, err := DialForOp(primarySock, "session.whoami", timeout)
		if err == nil {
			c.Close()
			t.Fatal("expected ENOTDIR dial error, got nil")
		}
		if primaryHits.Load() != 0 {
			t.Fatalf("primary hits=%d, want 0 (ENOTDIR must not fall back)", primaryHits.Load())
		}
	})

	t.Run("post-connect refusal on native socket does NOT fall back", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		nativeSock := filepath.Join(dir, "fleetd-native.sock")
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()
		nativeHits, stopNative := startMockServer(t, nativeSock, "native", "seats.classify")
		defer stopNative()

		t.Setenv(EnvNativeSock, nativeSock)
		setRouteWords(t, primarySock, "ops", "seats.classify")

		c, err := DialForOp(primarySock, "seats.classify", timeout)
		if err != nil {
			t.Fatalf("DialForOp: %v", err)
		}
		defer c.Close()
		if c.Path() != nativeSock {
			t.Fatalf("connected to %q, want native %q", c.Path(), nativeSock)
		}
		resp, err := c.Call(proto.Request{Op: "seats.classify"}, timeout)
		if err != nil {
			t.Fatalf("Call: %v", err)
		}
		if resp.OK || resp.Error != "op_not_native" {
			t.Fatalf("got %+v, want refusal op_not_native", resp)
		}
		if nativeHits.Load() != 1 || primaryHits.Load() != 0 {
			t.Fatalf("hits native=%d primary=%d, want 1/0 (must not fall back)", nativeHits.Load(), primaryHits.Load())
		}
	})

	t.Run("post-connect handshake failure marks NativePostConnectError and does NOT fall back", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		nativeSock := filepath.Join(dir, "bad-hello.sock")
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()

		ln, err := net.Listen("unix", nativeSock)
		if err != nil {
			t.Fatalf("listen bad-hello: %v", err)
		}
		var nativeHits atomic.Int32
		done := make(chan struct{})
		go func() {
			defer close(done)
			for {
				conn, err := ln.Accept()
				if err != nil {
					return
				}
				nativeHits.Add(1)
				conn.Close()
			}
		}()
		defer func() {
			ln.Close()
			<-done
		}()

		t.Setenv(EnvNativeSock, nativeSock)
		setRouteWords(t, primarySock, "ops", "session.whoami")

		c, err := DialForOp(primarySock, "session.whoami", timeout)
		if err == nil {
			c.Close()
			t.Fatal("expected handshake failure after native connect, got nil error")
		}
		if !IsNativePostConnect(err) {
			t.Fatalf("expected IsNativePostConnect(err)=true, got %T: %v", err, err)
		}
		if nativeHits.Load() != 1 || primaryHits.Load() != 0 {
			t.Fatalf("hits native=%d primary=%d, want 1/0 (must not fall back after connect)", nativeHits.Load(), primaryHits.Load())
		}
	})

	t.Run("writes never route to native even when listed in the route's ops", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		nativeSock := filepath.Join(dir, defaultNativeSockName)
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()
		nativeHits, stopNative := startMockServer(t, nativeSock, "native", "")
		defer stopNative()

		t.Setenv(EnvNativeSock, nativeSock)
		setRouteWords(t, primarySock, "ops", "chat.post,events.append,session.whoami")

		for _, forbidden := range []string{"chat.post", "events.append"} {
			if got := ResolveNative(primarySock, forbidden); got != "" {
				t.Fatalf("ResolveNative(%q) = %q, want empty", forbidden, got)
			}
			c, err := DialForOp(primarySock, forbidden, timeout)
			if err != nil {
				t.Fatalf("DialForOp(%q): %v", forbidden, err)
			}
			resp, err := c.Call(proto.Request{Op: forbidden}, timeout)
			c.Close()
			if err != nil {
				t.Fatalf("Call(%q): %v", forbidden, err)
			}
			if dataObject(t, resp)["served_by"] != "primary" {
				t.Fatalf("%q served by %s, want primary", forbidden, resp.Data)
			}
		}
		if nativeHits.Load() != 0 || primaryHits.Load() != 2 {
			t.Fatalf("hits native=%d primary=%d, want 0/2", nativeHits.Load(), primaryHits.Load())
		}
	})

	t.Run("hook op routes to native ONLY when event is in the route's events, falls back pre-byte, never post-connect", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		nativeSock := filepath.Join(dir, defaultNativeSockName)
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()
		nativeHits, stopNative := startMockServer(t, nativeSock, "native-hook", "")
		defer stopNative()

		// 0. the route's ops=hook.policy with EMPTY the route's events -> dials primary directly (zero native hits).
		t.Setenv(EnvNativeSock, nativeSock)
		setRouteWords(t, primarySock, "ops", "hook.policy")
		setRouteWords(t, primarySock, "events", "")
		c0, _, _, err := DialWaitForHook(primarySock, "Stop", timeout, timeout, 10*time.Millisecond, nil)
		if err != nil {
			t.Fatalf("DialWaitForHook Stop default empty: %v", err)
		}
		if c0.Path() != primarySock {
			c0.Close()
			t.Fatalf("connected to %q, want primary %q when the route's events is empty", c0.Path(), primarySock)
		}
		c0.Close()
		if nativeHits.Load() != 0 || primaryHits.Load() != 1 {
			t.Fatalf("hits native=%d primary=%d, want 0/1", nativeHits.Load(), primaryHits.Load())
		}

		// 1. the route's events=PreToolUse -> PreToolUse hits native, Stop still hits primary directly.
		setRouteWords(t, primarySock, "events", "PreToolUse")
		c, _, _, err := DialWaitForHook(primarySock, "PreToolUse", timeout, timeout, 10*time.Millisecond, nil)
		if err != nil {
			t.Fatalf("DialWaitForHook PreToolUse: %v", err)
		}
		if c.Path() != nativeSock {
			c.Close()
			t.Fatalf("connected to %q, want native %q", c.Path(), nativeSock)
		}
		resp, err := c.Call(proto.Request{Op: "hook"}, timeout)
		c.Close()
		if err != nil {
			t.Fatalf("Call hook: %v", err)
		}
		if dataObject(t, resp)["served_by"] != "native-hook" {
			t.Fatalf("unexpected resp: %s", resp.Data)
		}
		if nativeHits.Load() != 1 || primaryHits.Load() != 1 {
			t.Fatalf("hits native=%d primary=%d, want 1/1", nativeHits.Load(), primaryHits.Load())
		}

		cStop, _, _, err := DialWaitForHook(primarySock, "Stop", timeout, timeout, 10*time.Millisecond, nil)
		if err != nil {
			t.Fatalf("DialWaitForHook Stop non-listed: %v", err)
		}
		if cStop.Path() != primarySock {
			cStop.Close()
			t.Fatalf("Stop connected to %q, want primary %q", cStop.Path(), primarySock)
		}
		cStop.Close()
		if nativeHits.Load() != 1 || primaryHits.Load() != 2 {
			t.Fatalf("hits native=%d primary=%d, want 1/2", nativeHits.Load(), primaryHits.Load())
		}

		// 2. Absent native socket falls back pre-byte to primary.
		t.Setenv(EnvNativeSock, filepath.Join(dir, "absent-native.sock"))
		c2, _, _, err := DialWaitForHook(primarySock, "PreToolUse", timeout, timeout, 10*time.Millisecond, nil)
		if err != nil {
			t.Fatalf("DialWaitForHook ENOENT fallback: %v", err)
		}
		if c2.Path() != primarySock {
			c2.Close()
			t.Fatalf("connected to %q, want primary %q", c2.Path(), primarySock)
		}
		c2.Close()
		if primaryHits.Load() != 3 {
			t.Fatalf("primary hits=%d, want 3", primaryHits.Load())
		}

		// 3. Stale ECONNREFUSED native socket falls back pre-byte to primary.
		staleNative := filepath.Join(dir, "stale-hook-native.sock")
		staleLn, err := net.Listen("unix", staleNative)
		if err != nil {
			t.Fatalf("listen stale: %v", err)
		}
		staleLn.(*net.UnixListener).SetUnlinkOnClose(false)
		staleLn.Close()
		t.Setenv(EnvNativeSock, staleNative)
		c3, _, _, err := DialWaitForHook(primarySock, "PreToolUse", timeout, timeout, 10*time.Millisecond, nil)
		if err != nil {
			t.Fatalf("DialWaitForHook ECONNREFUSED fallback: %v", err)
		}
		if c3.Path() != primarySock {
			c3.Close()
			t.Fatalf("connected to %q, want primary %q", c3.Path(), primarySock)
		}
		c3.Close()
		if primaryHits.Load() != 4 {
			t.Fatalf("primary hits=%d, want 4", primaryHits.Load())
		}

		// 4. Post-connect handshake drop on native socket never falls back to primary.
		badSock := filepath.Join(dir, "bad-hook-hello.sock")
		badLn, err := net.Listen("unix", badSock)
		if err != nil {
			t.Fatalf("listen bad-hook-hello: %v", err)
		}
		var badHits atomic.Int32
		badDone := make(chan struct{})
		go func() {
			defer close(badDone)
			for {
				conn, err := badLn.Accept()
				if err != nil {
					return
				}
				badHits.Add(1)
				conn.Close()
			}
		}()
		defer func() {
			badLn.Close()
			<-badDone
		}()
		t.Setenv(EnvNativeSock, badSock)
		c4, _, _, err := DialWaitForHook(primarySock, "PreToolUse", timeout, timeout, 10*time.Millisecond, nil)
		if err == nil {
			c4.Close()
			t.Fatal("expected post-connect handshake error, got nil")
		}
		if !IsNativePostConnect(err) {
			t.Fatalf("expected IsNativePostConnect(err)=true, got %T: %v", err, err)
		}
		if badHits.Load() != 1 || primaryHits.Load() != 4 {
			t.Fatalf("badHits=%d primaryHits=%d, want 1/4 (must not fall back post-connect)", badHits.Load(), primaryHits.Load())
		}
	})

	t.Run("non-opted-in op and default OFF skip native socket", func(t *testing.T) {
		dir := shortTempDir(t)
		primarySock := filepath.Join(dir, "fleetd.sock")
		nativeSock := filepath.Join(dir, defaultNativeSockName)
		primaryHits, stopPrimary := startMockServer(t, primarySock, "primary", "")
		defer stopPrimary()
		nativeHits, stopNative := startMockServer(t, nativeSock, "native", "")
		defer stopNative()

		// Case 1: read op in Phase 1 set but NOT listed in the route's ops.
		t.Setenv(EnvNativeSock, nativeSock)
		setRouteWords(t, primarySock, "ops", "session.whoami")

		c, err := DialForOp(primarySock, "seats.classify", timeout)
		if err != nil {
			t.Fatalf("DialForOp non-opted-in: %v", err)
		}
		resp, err := c.Call(proto.Request{Op: "seats.classify"}, timeout)
		c.Close()
		if err != nil {
			t.Fatalf("Call: %v", err)
		}
		if dataObject(t, resp)["served_by"] != "primary" {
			t.Fatalf("unexpected resp: %s", resp.Data)
		}

		// Case 2: the route's ops empty (default OFF), even if FLEET_NATIVE_SOCK is set.
		setRouteWords(t, primarySock, "ops", "")
		c2, err := DialForOp(primarySock, "session.whoami", timeout)
		if err != nil {
			t.Fatalf("DialForOp default OFF: %v", err)
		}
		resp2, err := c2.Call(proto.Request{Op: "session.whoami"}, timeout)
		c2.Close()
		if err != nil {
			t.Fatalf("Call: %v", err)
		}
		if dataObject(t, resp2)["served_by"] != "primary" {
			t.Fatalf("unexpected resp: %s", resp2.Data)
		}
		if nativeHits.Load() != 0 || primaryHits.Load() != 2 {
			t.Fatalf("hits native=%d primary=%d, want 0/2", nativeHits.Load(), primaryHits.Load())
		}
	})
}

// SEATLESS CALLERS (systemd units and timers, a bare shell, the scoreboard smoke). A caller with no FLEET_CHAT_NAME still
// proves a key (a unit's enrolled key, the owner's), and the native front places it by that key exactly as Python does, so
// "*" pilots name it too: a listed read goes native. A named pilot list, a per-op ops_pilots canary, and the ops whose
// answer is the seat's (seatlessPythonOps) keep it on Python; a seated caller routes as it always did.
func TestSeatlessCallerRoutesNativeOnlyUnderStar(t *testing.T) {
	primary, native := liveRouteFixture(t)
	ops := []string{"hook", "hook.policy", "chat.rooms", "settings.get", "session.whoami"}

	for _, seatless := range []string{"", "   "} {
		noLaunchEnv(t, seatless)
		writeRouteFile(t, primary, routeDoc(1, "*", ops, []string{"PreToolUse"}))
		for _, op := range []string{"chat.rooms", "settings.get", "session.whoami"} {
			if got := ResolveNative(primary, op); got != native {
				t.Errorf("seatless %q under *: %s resolved %q, want native %q", seatless, op, got, native)
			}
		}
		c, err := DialForOp(primary, "chat.rooms", 2*time.Second)
		if err != nil {
			t.Fatalf("seatless DialForOp(chat.rooms): %v", err)
		}
		if c.Path() != native {
			t.Errorf("seatless chat.rooms dialed %q, want native %q", c.Path(), native)
		}
		c.Close()
		for _, op := range []string{"hook", "hook.policy"} {
			if got := ResolveNative(primary, op); got != "" {
				t.Errorf("seatless under *: %s resolved %q, want primary (the hook's answer is the seat's)", op, got)
			}
		}
		if got := ResolveNativeHook(primary, "PreToolUse"); got != "" {
			t.Errorf("seatless under *: PreToolUse hook resolved %q, want primary", got)
		}
		if got := hookDialPath(t, primary, "PreToolUse"); got != primary {
			t.Errorf("seatless under *: PreToolUse hook dialed %q, want primary %q", got, primary)
		}

		// An explicit seat list means only those seats, and a seatless caller is none of them.
		writeRouteFile(t, primary, routeDoc(2, []string{"ds41f"}, ops, []string{"PreToolUse"}))
		if got := ResolveNative(primary, "chat.rooms"); got != "" {
			t.Errorf("seatless under named pilots: chat.rooms resolved %q, want primary", got)
		}

		// A per-op canary list keeps a seatless caller on Python unless the entry is "*".
		canary := routeDoc(3, "*", ops, []string{})
		canary["ops_pilots"] = map[string][]string{"chat.rooms": {"ds41f"}, "settings.get": {"*"}, "hook": {"*"}}
		writeRouteFile(t, primary, canary)
		if got := ResolveNative(primary, "chat.rooms"); got != "" {
			t.Errorf("seatless, ops_pilots chat.rooms=[ds41f]: resolved %q, want primary", got)
		}
		if got := ResolveNative(primary, "settings.get"); got != native {
			t.Errorf("seatless, ops_pilots settings.get=[*]: resolved %q, want native", got)
		}
		if got := ResolveNative(primary, "hook"); got != "" {
			t.Errorf("seatless, ops_pilots hook=[*]: resolved %q, want primary (the hook's answer is the seat's)", got)
		}
		if got := ResolveNative(primary, "session.whoami"); got != native {
			t.Errorf("seatless, no ops_pilots entry for session.whoami: resolved %q, want native", got)
		}
		routeGeneration += 10
		writeRouteFile(t, primary, routeDoc(routeGeneration, "*", []string{}, []string{}))
	}

	// A seated caller routes exactly as before: "*" and its own name go native, hooks included; another seat's list does not.
	noLaunchEnv(t, "ds41f")
	writeRouteFile(t, primary, routeDoc(20, "*", ops, []string{"PreToolUse"}))
	for _, op := range []string{"chat.rooms", "hook", "hook.policy"} {
		if got := ResolveNative(primary, op); got != native {
			t.Errorf("seated under *: %s resolved %q, want native", op, got)
		}
	}
	if got := ResolveNativeHook(primary, "PreToolUse"); got != native {
		t.Errorf("seated under *: PreToolUse hook resolved %q, want native", got)
	}
	writeRouteFile(t, primary, routeDoc(21, []string{"k31"}, ops, []string{"PreToolUse"}))
	if got := ResolveNative(primary, "chat.rooms"); got != "" {
		t.Errorf("seated, not a named pilot: chat.rooms resolved %q, want primary", got)
	}
	writeRouteFile(t, primary, routeDoc(22, []string{"k31", "ds41f"}, ops, []string{"PreToolUse"}))
	if got := ResolveNative(primary, "chat.rooms"); got != native {
		t.Errorf("seated named pilot: chat.rooms resolved %q, want native", got)
	}
	seated := routeDoc(23, "*", ops, []string{})
	seated["ops_pilots"] = map[string][]string{"chat.rooms": {"ds41f"}, "settings.get": {"k31"}}
	writeRouteFile(t, primary, seated)
	if got := ResolveNative(primary, "chat.rooms"); got != native {
		t.Errorf("seated ops_pilots canary: chat.rooms resolved %q, want native", got)
	}
	if got := ResolveNative(primary, "settings.get"); got != "" {
		t.Errorf("seated, another seat's ops_pilots: settings.get resolved %q, want primary", got)
	}
}
