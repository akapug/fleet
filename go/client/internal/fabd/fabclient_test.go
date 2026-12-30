package fabd

import (
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestBindNoBindingRefuses(t *testing.T) {
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")
	_, err := Bind("")
	if err == nil || !strings.Contains(err.Error(), "no fabd bound") {
		t.Fatalf("Bind() err = %v, want no fabd bound", err)
	}
}

func TestBindGatewayAndIdentity(t *testing.T) {
	dir := t.TempDir()
	gwConf := `{"project":"p1","repo":"r1","gateway":{"host":"door.example","port":2222,"user":"fab","identity":"id_ed25519","known_hosts":"known_hosts"}}`
	if err := os.WriteFile(filepath.Join(dir, "fabd-client.json"), []byte(gwConf), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")
	b, err := Bind(dir)
	if err != nil {
		t.Fatalf("Bind(gateway): %v", err)
	}
	if b.Gateway == nil || b.Gateway.Host != "door.example" || b.Gateway.Port != "2222" {
		t.Fatalf("unexpected gateway binding: %+v", b.Gateway)
	}
	if b.Project != "p1" || b.Repo != "r1" {
		t.Fatalf("unexpected project/repo: %q/%q", b.Project, b.Repo)
	}

	idDir := t.TempDir()
	idConf := `{"socket":"/tmp/fabd.sock","identity":"id_ed25519","project":"p2","repo":"r2"}`
	if err := os.WriteFile(filepath.Join(idDir, "fabd-client.json"), []byte(idConf), 0o600); err != nil {
		t.Fatal(err)
	}
	b2, err := Bind(idDir)
	if err != nil {
		t.Fatalf("Bind(identity): %v", err)
	}
	if b2.Socket != "/tmp/fabd.sock" || b2.Identity != filepath.Join(idDir, "id_ed25519") {
		t.Fatalf("unexpected identity binding: %+v", b2)
	}
}

func TestRequestMarshalFlatAndGuardsProtocolFields(t *testing.T) {
	raw, err := json.Marshal(proto.Request{
		Op:     "job.get",
		Fields: map[string]any{"project": "p", "job": "job_123"},
	})
	if err != nil {
		t.Fatal(err)
	}
	var doc map[string]any
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	if doc["op"] != "job.get" || doc["project"] != "p" || doc["job"] != "job_123" {
		t.Fatalf("unexpected flat request: %s", raw)
	}
	if _, err := json.Marshal(proto.Request{Op: "job.get", Fields: map[string]any{"op": "evil"}}); err == nil {
		t.Fatal("expected protocol-owned field error")
	}
}

func TestResourcesMatchesFabdSchema(t *testing.T) {
	res, err := TestResources("4", "2", "1.5", "30")
	if err != nil {
		t.Fatal(err)
	}
	if res["cpu_millicores"] != int64(4000) {
		t.Fatalf("cpu_millicores = %v", res["cpu_millicores"])
	}
	if res["memory_bytes"] != int64(2*(1<<30)) {
		t.Fatalf("memory_bytes = %v", res["memory_bytes"])
	}
	if res["scratch_bytes"] != int64(1.5*(1<<30)) {
		t.Fatalf("scratch_bytes = %v", res["scratch_bytes"])
	}
	if res["wall_ms"] != int64(30*60000) {
		t.Fatalf("wall_ms = %v", res["wall_ms"])
	}
}

func TestInputManifestAndStageFollowOutside(t *testing.T) {
	outside := t.TempDir()
	extFile := filepath.Join(outside, "ext.txt")
	if err := os.WriteFile(extFile, []byte("followed-bytes\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	extDir := filepath.Join(outside, "subdir")
	if err := os.MkdirAll(extDir, 0o755); err != nil {
		t.Fatal(err)
	}

	src := t.TempDir()
	if err := os.WriteFile(filepath.Join(src, "local.txt"), []byte("local\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(extFile, filepath.Join(src, "ext.txt")); err != nil {
		t.Fatal(err)
	}
	if _, _, err := InputManifestFollowing(src, false); err == nil {
		t.Fatal("expected outside symlink refused without followOutside")
	}
	raw, blobs, err := InputManifestFollowing(src, true)
	if err != nil {
		t.Fatalf("InputManifestFollowing(true): %v", err)
	}
	if !strings.Contains(string(raw), `["ext.txt","file",`) || len(blobs) != 2 {
		t.Fatalf("unexpected manifest/blobs: %s (blobs=%d)", raw, len(blobs))
	}
	_, d1, err := StageInputFollowing(src, t.TempDir(), true)
	if err != nil {
		t.Fatalf("StageInputFollowing(true): %v", err)
	}
	_, d2, err := StageInputFollowing(src, t.TempDir(), true)
	if err != nil || d1 != d2 {
		t.Fatalf("StageInputFollowing deterministic check failed: d1=%q d2=%q err=%v", d1, d2, err)
	}

	dirLink := t.TempDir()
	if err := os.Symlink(extDir, filepath.Join(dirLink, "dirlink")); err != nil {
		t.Fatal(err)
	}
	_, _, err = InputManifestFollowing(dirLink, true)
	if err == nil || !strings.Contains(err.Error(), "never follows a link to a directory") || !strings.Contains(err.Error(), "cp -al ") {
		t.Fatalf("expected a directory-link refusal naming cp -al, got %v", err)
	}
	// The control: a link that names NOTHING still refuses with the file wording, so the new line is not a blanket.
	brokenLink := t.TempDir()
	if err := os.Symlink(filepath.Join(outside, "no-such-file"), filepath.Join(brokenLink, "broken")); err != nil {
		t.Fatal(err)
	}
	if _, _, err := InputManifestFollowing(brokenLink, true); err == nil || !strings.Contains(err.Error(), "names no file to send") {
		t.Fatalf("expected a dangling link to still say it names no file to send, got %v", err)
	}
}

func TestExitForAndB64Decode(t *testing.T) {
	if got := ExitFor(map[string]any{"state": "SUCCEEDED"}); got != 0 {
		t.Fatalf("SUCCEEDED exit = %d", got)
	}
	if got := ExitFor(map[string]any{"state": "FAILED", "exit_code": json.Number("7")}); got != 7 {
		t.Fatalf("FAILED(7) exit = %d", got)
	}
	if got := ExitFor(map[string]any{"state": "FAILED", "exit_code": nil, "failure_class": "infra"}); got != ExitUnknown {
		t.Fatalf("a job that never had an exit reads %d, want %d", got, ExitUnknown)
	}
	if got := ExitFor(map[string]any{"state": "CANCELLED"}); got != 130 {
		t.Fatalf("CANCELLED exit = %d", got)
	}
	raw, err := B64Decode("aGVs\nbG8=\n")
	if err != nil || string(raw) != "hello" {
		t.Fatalf("B64Decode = %q, %v", raw, err)
	}
}

func TestJobListRefusesMissingSubmittedByFilterEcho(t *testing.T) {
	dir, err := os.MkdirTemp("/tmp", "fab-oldfabd-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(dir) })
	sock := filepath.Join(dir, "fabd.sock")
	ln, err := net.Listen("unix", sock)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				if _, err := readDoc(conn); err != nil {
					return
				}
				_ = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": 1, "server": "old-fabd"})
				if _, err := readDoc(conn); err != nil {
					return
				}
				// Old fabd ignores submitted_by and omits it from filters.
				_ = proto.WriteFrame(conn, map[string]any{
					"ok":          true,
					"jobs":        []any{},
					"filters":     map[string]any{"own_fleet": false, "live": false},
					"next_before": nil,
				})
			}(c)
		}
	}()
	tok := "tok"
	b := &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
	_, err = JobListWithState(b, "p", false, "", 10, nil, "test-fleet/agent")
	if err == nil || !strings.Contains(err.Error(), "predates the submitter filter") {
		t.Fatalf("JobListWithState(old fabd) err = %v, want predates the submitter filter refusal", err)
	}
	_, err = JobListWithOptions(b, JobListOptions{
		Project: "p",
		Tree:    "e31218a721a4b09b67b8e32e633db8e2dc584eca",
		Compact: true,
	})
	if err == nil || !strings.Contains(err.Error(), "predates the tree filter") {
		t.Fatalf("JobListWithOptions(old fabd) err = %v, want predates the tree filter refusal", err)
	}
	_, err = JobListWithOptions(b, JobListOptions{
		Project: "p",
		Lane:    "lane/demo~2",
		Compact: true,
	})
	if err == nil || !strings.Contains(err.Error(), "predates the lane filter") {
		t.Fatalf("JobListWithOptions(old fabd) err = %v, want predates the lane filter refusal", err)
	}
	_, err = JobListWithOptions(b, JobListOptions{
		Project: "p",
		Seat:    "seat-one",
		Compact: true,
	})
	if err == nil || !strings.Contains(err.Error(), "predates the seat filter") {
		t.Fatalf("JobListWithOptions(old fabd) err = %v, want predates the seat filter refusal", err)
	}
}

func TestChunkTimeoutScalesWithBytesAndDoorTuning(t *testing.T) {
	got := ChunkTimeout(nil, 16<<20, 64<<20)
	// 30 + 64 + 8 = 102s
	if got != 102*time.Second {
		t.Fatalf("ChunkTimeout(shipped, 16MiB, 64MiB) = %v, want 102s", got)
	}
	// Door tuning overrides shipped defaults.
	b := &Binding{Gateway: &Door{Tuned: map[string]int64{
		"data_host_timeout_s":        10,
		"data_host_send_bytes_per_s": 1000,
		"data_host_read_bytes_per_s": 2000,
	}}}
	gotTuned := ChunkTimeout(b, 5000, 4000)
	// 10 + 5 + 2 = 17s
	if gotTuned != 17*time.Second {
		t.Fatalf("ChunkTimeout(tuned, 5000, 4000) = %v, want 17s", gotTuned)
	}
}

func TestInputLinkRefusalMatchesTheKernelWalk(t *testing.T) {
	for _, c := range []struct {
		entries []inputEntry
		want    string
	}{
		{[]inputEntry{{"d", "dir", ""}, {"d/l", "link", "../d"}}, ""},
		{[]inputEntry{{"l1", "link", "l2"}, {"l2", "link", "l1"}}, "a loop"},
		{[]inputEntry{{"d", "link", "."}, {"d/f", "file", ""}}, "sits under d"},
		{[]inputEntry{{"d", "dir", ""}, {"d/", "link", "."}}, "comes twice"},
		{[]inputEntry{{"e", "link", ""}}, "not a relative link"},
	} {
		got := inputLinkRefusal(c.entries)
		if (c.want == "") != (got == "") || !strings.Contains(got, c.want) {
			t.Fatalf("%v: %q, want %q", c.entries, got, c.want)
		}
	}
}
