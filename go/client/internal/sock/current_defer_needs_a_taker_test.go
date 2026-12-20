package sock

import (
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func deferTestEstate(t *testing.T) (primarySock, nativeSock string) {
	t.Helper()
	root, err := os.MkdirTemp("", "dt-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(root) })
	runDir := filepath.Join(root, "run")
	if err := os.MkdirAll(runDir, 0o700); err != nil {
		t.Fatal(err)
	}
	primarySock = filepath.Join(runDir, "fleetd.sock")
	nativeSock = filepath.Join(runDir, "fleetd-native.sock")
	phase := `{"pid":999999999,"boot_id":"test","start_ticks":1,"phase":"starting","since":0}`
	if err := os.WriteFile(filepath.Join(root, "serve-phase.json"), []byte(phase), 0o600); err != nil {
		t.Fatal(err)
	}
	if deferralTaker(primarySock) {
		t.Fatalf("expected non-ready dead serve-phase to have no deferral taker")
	}
	return primarySock, nativeSock
}

func dialFakeNative(t *testing.T, nativeSock string) *Client {
	t.Helper()
	var zero Client
	c, err := dial(nativeSock, time.Second, zero.key)
	if err != nil {
		t.Fatalf("dial fake native %s: %v", nativeSock, err)
	}
	c.native = true
	return c
}

func serveFakeNative(t *testing.T, nativeSock string, handle func(n int64, conn net.Conn, ln net.Listener)) {
	t.Helper()
	ln, err := net.Listen("unix", nativeSock)
	if err != nil {
		t.Fatalf("listen %s: %v", nativeSock, err)
	}
	t.Cleanup(func() { _ = ln.Close() })
	var count atomic.Int64
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			n := count.Add(1)
			go func(conn net.Conn, n int64) {
				defer conn.Close()
				var hello map[string]any
				if proto.ReadFrame(conn, &hello) != nil {
					return
				}
				_ = proto.WriteFrame(conn, proto.HelloAck{
					OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: "mock", DomainID: "test", Challenge: "00112233",
				})
				var req map[string]any
				if proto.ReadFrame(conn, &req) != nil {
					return
				}
				handle(n, conn, ln)
			}(conn, n)
		}
	}()
}

func TestCallOrDeferCapsSleepAcrossManyIterations(t *testing.T) {
	primarySock, nativeSock := deferTestEstate(t)
	var asked atomic.Int64
	serveFakeNative(t, nativeSock, func(_ int64, conn net.Conn, _ net.Listener) {
		asked.Add(1)
		_ = proto.WriteFrame(conn, proto.Response{
			OK:     false,
			Error:  "op_not_native",
			Detail: "saturated: lane hello is full",
		})
	})
	c := dialFakeNative(t, nativeSock)
	defer c.Close()
	resp, err := c.CallOrDefer(primarySock, proto.Request{Op: "session.whoami"}, 5600*time.Millisecond, nil)
	if err != nil {
		t.Fatalf("CallOrDefer returned error: %v", err)
	}
	if resp.OK || resp.Error != "op_not_native" {
		t.Fatalf("want last op_not_native refusal, got %+v", resp)
	}
	n := asked.Load()
	if n < 46 {
		t.Fatalf("expected >45 defer iterations inside 5.6s bound, got %d", n)
	}
	if n > 70 {
		t.Fatalf("sleep overflowed and spun: got %d defer calls in 5.6s (want <= 70)", n)
	}
}

func TestCallOrDeferPreservesLastRefusalOnDialError(t *testing.T) {
	primarySock, nativeSock := deferTestEstate(t)
	serveFakeNative(t, nativeSock, func(n int64, conn net.Conn, ln net.Listener) {
		_ = proto.WriteFrame(conn, proto.Response{
			OK:     false,
			Error:  "op_not_native",
			Detail: "saturated: lane hello is full",
		})
		if n == 1 {
			_ = ln.Close()
			_ = os.Remove(nativeSock)
		}
	})
	c := dialFakeNative(t, nativeSock)
	defer c.Close()
	began := time.Now()
	resp, err := c.CallOrDefer(primarySock, proto.Request{Op: "session.whoami"}, 900*time.Millisecond, nil)
	elapsed := time.Since(began)
	if err != nil {
		t.Fatalf("dial error on defer retry must preserve last refusal, got err=%v", err)
	}
	if resp.OK || resp.Error != "op_not_native" || !strings.HasPrefix(resp.Detail, "saturated:") {
		t.Fatalf("want last saturated op_not_native refusal, got %+v", resp)
	}
	if elapsed >= 400*time.Millisecond {
		t.Fatalf("dial error must return last refusal immediately instead of looping to deadline: took %v", elapsed)
	}
}

func TestCallOrDeferPreservesLastRefusalOnCallError(t *testing.T) {
	primarySock, nativeSock := deferTestEstate(t)
	serveFakeNative(t, nativeSock, func(n int64, conn net.Conn, _ net.Listener) {
		if n == 1 {
			_ = proto.WriteFrame(conn, proto.Response{
				OK:     false,
				Error:  "op_not_native",
				Detail: "saturated: lane hello is full",
			})
		}
		// Connection 2 closes immediately after reading the request (EOF -> cerr != nil).
	})
	c := dialFakeNative(t, nativeSock)
	defer c.Close()
	resp, err := c.CallOrDefer(primarySock, proto.Request{Op: "session.whoami"}, 1500*time.Millisecond, nil)
	if err != nil {
		t.Fatalf("call error on defer retry must preserve last refusal, got err=%v", err)
	}
	if resp.OK || resp.Error != "op_not_native" || !strings.HasPrefix(resp.Detail, "saturated:") {
		t.Fatalf("want last saturated op_not_native refusal, got %+v", resp)
	}
}
