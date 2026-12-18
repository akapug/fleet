package main

import (
	"fmt"
	"net"
	"os"
	"path/filepath"
	"reflect"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

// A synthetic artifact reply through the real hello/request/frame/raw-stream seam. No payload executes.
func artifactReply(t *testing.T, bundle []byte, denied bool) (*fabd.Binding, <-chan error) {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "artifact-wire-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	socket := filepath.Join(dir, "s")
	ln, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	ended := make(chan error, 1)
	go func() {
		ended <- func() error {
			conn, err := ln.Accept()
			if err != nil {
				return err
			}
			defer conn.Close()
			var hello, request map[string]any
			if err := proto.ReadFrame(conn, &hello); err != nil {
				return err
			}
			if hello["op"] != "hello" {
				return fmt.Errorf("unexpected hello: %v", hello)
			}
			if err := proto.WriteFrame(conn, map[string]any{"ok": true}); err != nil {
				return err
			}
			if err := proto.ReadFrame(conn, &request); err != nil {
				return err
			}
			if !reflect.DeepEqual(request, map[string]any{"op": "job.artifacts", "project": "p", "job": "job_test"}) {
				return fmt.Errorf("unexpected request: %v", request)
			}
			if denied {
				return proto.WriteFrame(conn, map[string]any{"ok": false, "error": "DENIED", "detail": "no grant"})
			}
			if err := proto.WriteFrame(conn, map[string]any{"ok": true}); err != nil {
				return err
			}
			_, err = conn.Write(bundle)
			return err
		}()
	}()
	return &fabd.Binding{Socket: socket}, ended
}
