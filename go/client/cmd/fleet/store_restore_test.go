package main

import (
	"net"
	"os"
	"path/filepath"
	"reflect"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// Exercise the release's route handlers over authenticated transport; a missing
// handler is a broken port even when the command parser itself accepts argv.
func TestRestoredStoreVerbsUseNativeTransportAndNeverDeclineToLegacy(t *testing.T) {
	dir, err := os.MkdirTemp("", "store-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	socket := filepath.Join(dir, "s.sock")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	listener.(*net.UnixListener).SetDeadline(time.Now().Add(15 * time.Second))
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	cases := [][]string{
		{"gates", "fixture-rule", "--add", "lexicon:roost"},
		{"gates", "fixture-rule", "--remove", "lexicon:roost"},
		{"gates", "fixture-rule", "--set", ""},
		{"gloss", "fixture-rule", "--clear"},
		{"reject", "fixture-rule", "inference was wrong"},
		{"xrev-clear", "fixture-rule", "--by", "fixture-reader"},
		{"confirm", "fixture-rule", "--rescope"},
		{"practice", "--write"},
	}
	requests := make(chan map[string]any, len(cases))
	finished := make(chan error, 1)
	go func() {
		for range cases {
			conn, err := listener.Accept()
			if err != nil {
				finished <- err
				return
			}
			conn.SetDeadline(time.Now().Add(5 * time.Second))
			var hello, request map[string]any
			err = proto.ReadFrame(conn, &hello)
			if err == nil {
				err = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version,
					"min_proto": proto.Version, "max_proto": proto.Version,
					"domain_id": "synthetic", "challenge": "synthetic"})
			}
			if err == nil {
				err = proto.ReadFrame(conn, &request)
			}
			if err == nil {
				requests <- request
				// Even an older native server returning moved:false must not
				// cause a store write to execute on the retired runtime.
				err = proto.WriteFrame(conn, map[string]any{"ok": true,
					"data": map[string]any{"moved": false, "rc": 2, "stdout": "", "stderr": ""}})
			}
			conn.Close()
			if err != nil {
				finished <- err
				return
			}
		}
		finished <- nil
	}()
	for _, args := range cases {
		handler, ok := routeHandlers["fleet store "+args[0]]
		if !ok {
			t.Fatalf("%q has no native route handler", args)
		}
		got := handler(args[1:], routeCall{socket: socket, timeout: 5 * time.Second})
		if !got.served || got.exit != 2 || got.miss != nil {
			t.Fatalf("%q fell through: %+v", args, got)
		}
		request := <-requests
		want := make([]any, len(args))
		for i, arg := range args {
			want[i] = arg
		}
		if request["op"] != "store.command" || !reflect.DeepEqual(request["args"], want) {
			t.Fatalf("native request changed source words: %v, want %q", request, args)
		}
		if request["cwd"] == "" {
			t.Fatal("native query lens absent")
		}
	}
	if err := <-finished; err != nil {
		t.Fatal(err)
	}
}
