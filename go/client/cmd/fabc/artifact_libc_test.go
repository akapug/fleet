package main

import (
	"archive/tar"
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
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

func TestArtifactLibcReportingPreservesDigestChecks(t *testing.T) {
	raw, err := os.ReadFile("../../../tests/fixtures/artifact-libc.json")
	if err != nil {
		t.Fatal(err)
	}
	var rows []struct {
		Case     string          `json:"case"`
		Metadata json.RawMessage `json:"metadata"`
		Label    string          `json:"label"`
	}
	if err := json.Unmarshal(raw, &rows); err != nil || len(rows) != 9 {
		t.Fatalf("fixtures: %d, %v", len(rows), err)
	}
	for _, row := range rows {
		for _, damaged := range []bool{false, true} {
			t.Run(fmt.Sprintf("%s/damaged=%v", row.Case, damaged), func(t *testing.T) {
				base := t.TempDir()
				t.Setenv("FAB_ARTIFACT_DIR", base)
				t.Setenv("FAB_ARTIFACT_TRIES", "1") // one connection is served; the retry is tests/fabd/test_old_forms_compiled.py's
				payload := []byte("inert synthetic artifact\n")
				sum := sha256.Sum256(payload)
				manifest := map[string]any{"files": map[string]string{"result.bin": hex.EncodeToString(sum[:])}, "failed": map[string]string{}}
				if row.Metadata != nil {
					manifest["build_host_libc"] = row.Metadata
				}
				metadata, err := json.Marshal(manifest)
				if err != nil {
					t.Fatal(err)
				}
				if damaged {
					payload = []byte("damaged")
				}
				var bundle bytes.Buffer
				writer := tar.NewWriter(&bundle)
				for _, entry := range []struct {
					name string
					data []byte
				}{{".fabd-artifacts.json", metadata}, {"tree/result.bin", payload}} {
					if err := writer.WriteHeader(&tar.Header{Name: entry.name, Mode: 0o600, Size: int64(len(entry.data))}); err != nil {
						t.Fatal(err)
					}
					if _, err := writer.Write(entry.data); err != nil {
						t.Fatal(err)
					}
				}
				if err := writer.Close(); err != nil {
					t.Fatal(err)
				}
				binding, ended := artifactReply(t, bundle.Bytes(), false)
				var said []string
				got := fetchArtifacts(binding, "p", "job_test", func(line string) { said = append(said, line) })
				if err := <-ended; err != nil {
					t.Fatal(err)
				}
				if got == damaged {
					t.Fatalf("fetch = %v, damaged = %v", got, damaged)
				}
				destination := filepath.Join(base, "job_test")
				if damaged {
					if _, err := os.Stat(destination); !os.IsNotExist(err) || len(said) != 0 {
						t.Fatalf("damaged copy published: %v, %v", err, said)
					}
				} else {
					data, err := os.ReadFile(filepath.Join(destination, "result.bin"))
					if err != nil || !bytes.Equal(data, payload) {
						t.Fatalf("payload: %q, %v", data, err)
					}
					want := []string{"artifact build-host libc: " + row.Label + " (provenance only; not a binary ABI requirement or compatibility check)", "artifacts in " + destination}
					if !reflect.DeepEqual(said, want) {
						t.Fatalf("report = %v, want %v", said, want)
					}
				}
			})
		}
	}
}

func TestArtifactLibcDoesNotOverrideAuthorization(t *testing.T) {
	base := t.TempDir()
	t.Setenv("FAB_ARTIFACT_DIR", base)
	t.Setenv("FAB_ARTIFACT_TRIES", "1")
	binding, ended := artifactReply(t, nil, true)
	var said []string
	if fetchArtifacts(binding, "p", "job_test", func(line string) { said = append(said, line) }) {
		t.Fatal("authorization refusal ignored")
	}
	if err := <-ended; err != nil {
		t.Fatal(err)
	}
	entries, err := os.ReadDir(base)
	if err != nil || len(entries) != 0 || len(said) != 0 {
		t.Fatalf("refused copy published: %v, %v, %v", entries, said, err)
	}
}
