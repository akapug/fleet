package main

import (
	"net"
	"path/filepath"
	"reflect"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestLandMeterSendsTheLandServicesOwnWords(t *testing.T) {
	socket := filepath.Join(t.TempDir(), "socket")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	requests := make(chan map[string]any, 1)
	go func() {
		conn, err := listener.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		var hello, request map[string]any
		if proto.ReadFrame(conn, &hello) != nil {
			return
		}
		if proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version, "min_proto": proto.Version, "max_proto": proto.Version, "domain_id": "fixture", "challenge": "fixture"}) != nil {
			return
		}
		if proto.ReadFrame(conn, &request) != nil {
			return
		}
		requests <- request
		proto.WriteFrame(conn, map[string]any{"ok": true, "data": map[string]any{"lines": []string{"{}"}, "rc": 0}})
	}()
	handler := routeHandlers["fleet land meter"]
	if handler == nil {
		t.Fatal("fleet land meter has no handler")
	}
	got := handler([]string{"--key-file", writeSeatKey(t), "--json"}, routeCall{socket: socket})
	if !got.served || got.exit != 0 {
		t.Fatalf("outcome %+v", got)
	}
	select {
	case request := <-requests:
		fields, _ := request["fields"].(map[string]any)
		if fields == nil {
			fields = request
		}
		words, _ := fields["words"].([]any)
		if want := []any{"land", "meter", "--json"}; !reflect.DeepEqual(words, want) {
			t.Fatalf("words %v, want %v (request %v)", words, want, request)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("no request reached the front")
	}
}
