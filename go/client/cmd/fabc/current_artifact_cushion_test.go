package main


import (
	"archive/tar"
	"bytes"
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

const (
	cushionMiB      = int64(1) << 20
	cushionGiB      = int64(1) << 30
	cushionArtifact = 2 * cushionGiB  // the fake artifact
	cushionSlack    = 64 * cushionMiB // read this far past the bound and the fake fabd calls the client unguarded
)

type fakeFabd struct {
	binding     *fabd.Binding
	sent        atomic.Int64
	connections atomic.Int64
	unguarded   atomic.Bool
	done        chan struct{}
}

// streamingFabd answers one job.artifacts with cushionArtifact zero bytes, one MiB at a time, until the client hangs up.
func streamingFabd(t *testing.T, room int64) *fakeFabd {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "artifact-cushion-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	socket := filepath.Join(dir, "s")
	ln, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	f := &fakeFabd{binding: &fabd.Binding{Socket: socket}, done: make(chan struct{})}
	t.Cleanup(func() { ln.Close(); <-f.done })
	go func() {
		defer close(f.done)
		conn, err := ln.Accept()
		if err != nil {
			return
		}
		defer conn.Close()
		f.connections.Add(1)
		var hello, request map[string]any
		if proto.ReadFrame(conn, &hello) != nil || proto.WriteFrame(conn, map[string]any{"ok": true}) != nil ||
			proto.ReadFrame(conn, &request) != nil || proto.WriteFrame(conn, map[string]any{"ok": true, "stream": "tar"}) != nil {
			return
		}
		chunk := make([]byte, cushionMiB)
		for f.sent.Load() < cushionArtifact {
			if f.sent.Load() > room+cushionSlack {
				f.unguarded.Store(true)
				return
			}
			if _, err := conn.Write(chunk); err != nil {
				return // the client hung up
			}
			f.sent.Add(cushionMiB)
		}
	}()
	return f
}

func fetchOnFakeDisk(t *testing.T, f *fakeFabd, free int64) (bool, string, string) {
	t.Helper()
	base := t.TempDir()
	t.Setenv("FAB_ARTIFACT_DIR", base)
	t.Setenv("FAB_ARTIFACT_TRIES", "1")
	real := diskFree
	diskFree = func(string) (int64, error) { return free, nil }
	t.Cleanup(func() { diskFree = real })
	stderr := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	read := make(chan string)
	go func() {
		var said bytes.Buffer
		io.Copy(&said, r)
		read <- said.String()
	}()
	got := fetchArtifacts(f.binding, "p", "job_big", nil)
	w.Close()
	os.Stderr = stderr
	return got, <-read, base
}

func assertNothingLeft(t *testing.T, base string) {
	t.Helper()
	entries, err := os.ReadDir(base)
	if err != nil || len(entries) != 0 {
		t.Fatalf("a partial download or delivery was left behind: %v %v", entries, err)
	}
}

func TestArtifactFetchOntoADiskInsideItsCushionTakesNoByte(t *testing.T) {
	f := streamingFabd(t, 0)
	got, said, base := fetchOnFakeDisk(t, f, cushionGiB) // a fake filesystem with 1 GiB free, under the 2 GiB cushion
	if got {
		t.Fatal("the fetch was delivered")
	}
	if n := f.connections.Load(); n != 0 {
		t.Fatalf("fabd was dialed %d times; the refusal comes first", n)
	}
	for _, words := range []string{"REFUSED for job_big", "1.00 GiB free", "client.artifact_cushion_bytes keeps 2.00 GiB"} {
		if !strings.Contains(said, words) {
			t.Fatalf("missing %q in %q", words, said)
		}
	}
	assertNothingLeft(t, base)
}

func TestArtifactStreamOf2GiBStopsAtTheCushionAndIsDeleted(t *testing.T) {
	room := 4 * cushionMiB
	f := streamingFabd(t, room)
	got, said, base := fetchOnFakeDisk(t, f, fabd.ArtifactCushionBytes(nil)+room)
	if got {
		t.Fatal("the fetch was delivered")
	}
	if f.unguarded.Load() {
		t.Fatalf("the client read %d bytes past a bound of %d", f.sent.Load(), room)
	}
	for _, words := range []string{"STOPPED for job_big at 4.0 MiB", "client.artifact_cushion_bytes keeps 2.00 GiB", "partial download was deleted"} {
		if !strings.Contains(said, words) {
			t.Fatalf("missing %q in %q", words, said)
		}
	}
	assertNothingLeft(t, base)
}

func TestArtifactSettingsMatchTheShippedDefaults(t *testing.T) {
	if got := fabd.ArtifactCushionBytes(nil); got != 2*cushionGiB {
		t.Fatalf("client.artifact_cushion_bytes %d", got)
	}
	if got := fabd.ArtifactMaxBytes(nil); got != 0 {
		t.Fatalf("client.artifact_max_bytes %d", got)
	}
}

func TestArtifactFilesThatWouldPassTheCushionWhenUnpackedAreNotUnpacked(t *testing.T) {
	body := bytes.Repeat([]byte("x"), 4096)
	sum := sha256.Sum256(body)
	manifest, err := json.Marshal(map[string]any{
		"files":  map[string]string{"a.bin": hex.EncodeToString(sum[:])},
		"failed": map[string]string{},
	})
	if err != nil {
		t.Fatal(err)
	}
	var bundle bytes.Buffer
	tw := tar.NewWriter(&bundle)
	for _, entry := range []struct {
		name string
		data []byte
	}{{".fabd-artifacts.json", manifest}, {"tree/a.bin", body}} {
		if err := tw.WriteHeader(&tar.Header{Name: entry.name, Mode: 0o600, Size: int64(len(entry.data))}); err != nil {
			t.Fatal(err)
		}
		if _, err := tw.Write(entry.data); err != nil {
			t.Fatal(err)
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	binding, ended := artifactReply(t, bundle.Bytes(), false)
	base := t.TempDir()
	t.Setenv("FAB_ARTIFACT_DIR", base)
	t.Setenv("FAB_ARTIFACT_TRIES", "1")
	cushion := fabd.ArtifactCushionBytes(nil)
	readings := []int64{cushion + cushionGiB, cushion + 100}
	calls := 0
	real := diskFree
	diskFree = func(string) (int64, error) {
		i := calls
		if i >= len(readings) {
			i = len(readings) - 1
		}
		calls++
		return readings[i], nil
	}
	t.Cleanup(func() { diskFree = real })
	stderr := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	read := make(chan string)
	go func() {
		var said bytes.Buffer
		io.Copy(&said, r)
		read <- said.String()
	}()
	got := fetchArtifacts(binding, "p", "job_test", nil)
	w.Close()
	os.Stderr = stderr
	said := <-read
	if err := <-ended; err != nil {
		t.Fatal(err)
	}
	if got {
		t.Fatal("the fetch was delivered past the unpack cushion")
	}
	if !strings.Contains(said, "unpacking them would pass") {
		t.Fatalf("missing unpack refusal in %q", said)
	}
	assertNothingLeft(t, base)
}
