package sock

import (
	"net"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestZeroTimeoutDoesNotExpireHandshake(t *testing.T) {
	client, server := net.Pipe()
	t.Cleanup(func() { client.Close(); server.Close() })
	done := make(chan error, 1)
	go func() {
		var hello map[string]any
		if err := proto.ReadFrame(server, &hello); err != nil {
			done <- err
			return
		}
		done <- proto.WriteFrame(server, proto.HelloAck{OK: true, MinProto: proto.Version, MaxProto: proto.Version})
	}()
	c := &Client{conn: client}
	if err := c.handshake(0); err != nil {
		t.Fatal(err)
	}
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}

func TestZeroTimeoutDoesNotExpireCall(t *testing.T) {
	client, server := net.Pipe()
	t.Cleanup(func() { client.Close(); server.Close() })
	done := make(chan error, 1)
	go func() {
		var request proto.Request
		if err := proto.ReadFrame(server, &request); err != nil {
			done <- err
			return
		}
		done <- proto.WriteFrame(server, proto.Response{OK: true})
	}()
	c := &Client{conn: client}
	response, err := c.Call(proto.Request{Op: "synthetic.read"}, 0)
	if err != nil || !response.OK {
		t.Fatalf("response=%+v error=%v", response, err)
	}
	if err := <-done; err != nil {
		t.Fatal(err)
	}
}
