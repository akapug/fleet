package main

import (
	"archive/tar"
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

// TestOnlyAnUnpackedDeliveryIsConfirmed: a node may delete output its receiver confirmed, so the client says "received" once,
// after every file stands checked under the job's name, naming the manifest it unpacked, and never for a damaged stream, a cut
// one, or a fabd that did not ask.
func TestOnlyAnUnpackedDeliveryIsConfirmed(t *testing.T) {
	const body = "{\"rows\": 3}\n"
	hexOf := func(b []byte) string { sum := sha256.Sum256(b); return hex.EncodeToString(sum[:]) }
	manifest, err := json.Marshal(map[string]any{"files": map[string]string{"out.json": hexOf([]byte(body))}, "failed": map[string]string{}})
	if err != nil {
		t.Fatal(err)
	}
	bundle := func(content string) []byte {
		var buf bytes.Buffer
		w := tar.NewWriter(&buf)
		for _, e := range [][2]string{{".fabd-artifacts.json", string(manifest)}, {"tree/out.json", content}} {
			if err := w.WriteHeader(&tar.Header{Name: e[0], Mode: 0o600, Size: int64(len(e[1]))}); err != nil {
				t.Fatal(err)
			}
			if _, err := w.Write([]byte(e[1])); err != nil {
				t.Fatal(err)
			}
		}
		if err := w.Close(); err != nil {
			t.Fatal(err)
		}
		return buf.Bytes()
	}
	asked := map[string]any{"ok": true, "stream": "tar", "confirm": true}
	for name, c := range map[string]struct {
		reply     map[string]any
		stream    []byte
		delivered bool
		confirms  int
	}{
		"whole":             {asked, bundle(body), true, 1},
		"fabd did not ask":  {map[string]any{"ok": true, "stream": "tar"}, bundle(body), true, 0},
		"damaged":           {asked, bundle("x"), false, 0},
		"cut in the middle": {asked, bundle(body)[:700], false, 0},
	} {
		t.Run(name, func(t *testing.T) {
			dir, err := os.MkdirTemp("/tmp", "artifact-confirm-")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { os.RemoveAll(dir) })
			ln, err := net.Listen("unix", filepath.Join(dir, "s"))
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { ln.Close() })
			base := t.TempDir()
			var mu sync.Mutex
			var said []map[string]any
			serve := func(conn net.Conn) {
				defer conn.Close()
				var hello, request map[string]any
				if proto.ReadFrame(conn, &hello) != nil || proto.WriteFrame(conn, map[string]any{"ok": true}) != nil || proto.ReadFrame(conn, &request) != nil {
					return
				}
				if request["op"] == "job.artifacts" {
					if proto.WriteFrame(conn, c.reply) == nil {
						_, _ = conn.Write(c.stream)
					}
					return
				}
				if got, err := os.ReadFile(filepath.Join(base, "job_1", "out.json")); err != nil || string(got) != body {
					t.Errorf("confirmed before the delivery stood: %q, %v", got, err)
				}
				mu.Lock()
				said = append(said, request)
				mu.Unlock()
				_ = proto.WriteFrame(conn, map[string]any{"ok": false, "error": "UNAVAILABLE", "detail": "the node is away"})
			}
			go func() {
				for {
					conn, err := ln.Accept()
					if err != nil {
						return
					}
					go serve(conn)
				}
			}()
			t.Setenv("FAB_ARTIFACT_DIR", base)
			t.Setenv("FAB_ARTIFACT_TRIES", "2")
			t.Setenv("FAB_ARTIFACT_RETRY_S", "0")
			if got := fetchArtifacts(&fabd.Binding{Socket: filepath.Join(dir, "s")}, "p", "job_1", nil); got != c.delivered {
				t.Fatalf("delivered = %v", got)
			}
			mu.Lock()
			defer mu.Unlock()
			if len(said) != c.confirms {
				t.Fatalf("%d confirmations, want %d: %v", len(said), c.confirms, said)
			}
			if c.confirms == 1 && (said[0]["op"] != "job.artifacts_received" || said[0]["project"] != "p" || said[0]["job"] != "job_1" || said[0]["manifest"] != hexOf(manifest)) {
				t.Fatalf("confirmed %v", said[0])
			}
		})
	}
}
