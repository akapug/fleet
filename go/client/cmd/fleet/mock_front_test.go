package main

import (
	"net"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// mockFront is the unix-socket stand-in the native retry tests used to write
// out per server: listen, accept in a loop, read the hello, answer it, then
// hand the connection to after (hit counters and request reading live there).
// A connection whose hello does not read is closed without an answer. stop
// closes the listener and waits for the accept loop; it is also registered
// with t.Cleanup, so a caller may still defer it.
func mockFront(t *testing.T, sock, server string, after func(conn net.Conn)) (ln net.Listener, stop func()) {
	t.Helper()
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatalf("listen %s: %v", sock, err)
	}
	done := make(chan struct{})
	go func() {
		defer close(done)
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func() {
				defer c.Close()
				var h map[string]any
				if proto.ReadFrame(c, &h) != nil {
					return
				}
				_ = proto.WriteFrame(c, proto.HelloAck{
					OK: true, MinProto: proto.Version, MaxProto: proto.Version,
					Server: server, DomainID: "test", Challenge: "00112233",
				})
				after(c)
			}()
		}
	}()
	stop = func() {
		ln.Close()
		<-done
	}
	t.Cleanup(stop)
	return ln, stop
}
