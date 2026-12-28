package fabd

import (
	"archive/tar"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestAudit17BindForJobRefusesProjectTraversal(t *testing.T) {
	base := t.TempDir()
	fabHome := filepath.Join(base, "fab-home")
	if err := os.MkdirAll(fabHome, 0o700); err != nil {
		t.Fatal(err)
	}
	evilRoot := filepath.Join(base, "evil-outside", "fabd-client")
	if err := os.MkdirAll(evilRoot, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(evilRoot, "token"), []byte("evil-tok\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	evilConf := `{"socket":"/tmp/evil-traversal.sock","token_file":"token","project":"evil","repo":"r"}`
	if err := os.WriteFile(filepath.Join(evilRoot, "fabd-client.json"), []byte(evilConf), 0o600); err != nil {
		t.Fatal(err)
	}

	t.Setenv("FAB_HOME", fabHome)
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")

	b, err := BindForJob("", "../evil-outside", "")
	if err == nil {
		t.Fatalf("BindForJob traversed outside FAB_HOME and bound %+v; want refusal", b)
	}
}

func writeTestTar(t *testing.T, path string, entries []struct {
	hdr  tar.Header
	body string
}) {
	t.Helper()
	f, err := os.Create(path)
	if err != nil {
		t.Fatal(err)
	}
	tw := tar.NewWriter(f)
	for _, e := range entries {
		h := e.hdr
		if h.Typeflag == tar.TypeReg {
			h.Size = int64(len(e.body))
		}
		if err := tw.WriteHeader(&h); err != nil {
			t.Fatal(err)
		}
		if h.Typeflag == tar.TypeReg && len(e.body) > 0 {
			if _, err := tw.Write([]byte(e.body)); err != nil {
				t.Fatal(err)
			}
		}
	}
	if err := tw.Close(); err != nil {
		t.Fatal(err)
	}
	if err := f.Close(); err != nil {
		t.Fatal(err)
	}
}

func TestAudit17ExtractDataRefusesTreeSymlinkEscape(t *testing.T) {
	t.Parallel()
	t.Run("symlink_inside_tree_escapes_tree", func(t *testing.T) {
		dir := t.TempDir()
		tarPath := filepath.Join(dir, "escape.tar")
		writeTestTar(t, tarPath, []struct {
			hdr  tar.Header
			body string
		}{
			{hdr: tar.Header{Name: ".fabd-artifacts.json", Typeflag: tar.TypeReg, Mode: 0o644}, body: `{"files":{}}`},
			{hdr: tar.Header{Name: "tree", Typeflag: tar.TypeDir, Mode: 0o755}},
			{hdr: tar.Header{Name: "tree/escape", Typeflag: tar.TypeSymlink, Linkname: "../other-job"}},
		})
		outDir := filepath.Join(dir, "scratch")
		if err := os.MkdirAll(outDir, 0o700); err != nil {
			t.Fatal(err)
		}
		if err := extractData(tarPath, outDir); err == nil {
			t.Fatalf("extractData accepted symlink tree/escape -> ../other-job which escapes published tree/")
		}
	})

	t.Run("tree_itself_is_symlink", func(t *testing.T) {
		dir := t.TempDir()
		tarPath := filepath.Join(dir, "treesym.tar")
		writeTestTar(t, tarPath, []struct {
			hdr  tar.Header
			body string
		}{
			{hdr: tar.Header{Name: ".fabd-artifacts.json", Typeflag: tar.TypeReg, Mode: 0o644}, body: `{"files":{}}`},
			{hdr: tar.Header{Name: "real", Typeflag: tar.TypeDir, Mode: 0o755}},
			{hdr: tar.Header{Name: "tree", Typeflag: tar.TypeSymlink, Linkname: "real"}},
		})
		outDir := filepath.Join(dir, "scratch")
		if err := os.MkdirAll(outDir, 0o700); err != nil {
			t.Fatal(err)
		}
		if err := extractData(tarPath, outDir); err == nil {
			t.Fatalf("extractData accepted symlink at top-level tree -> real")
		}
	})
}

func TestAudit17SendBlobsRefusesBadOffsetsAndUnknownDigest(t *testing.T) {
	restore := SetRetryDelays([]time.Duration{time.Millisecond})
	defer restore()

	srcDir := t.TempDir()
	fPath := filepath.Join(srcDir, "a.bin")
	if err := os.WriteFile(fPath, []byte("0123456789"), 0o600); err != nil {
		t.Fatal(err)
	}
	blobs := map[string]blobRef{
		"digA": {source: fPath, size: 10},
	}
	scope := func(extra map[string]any) map[string]any {
		m := map[string]any{"project": "p", "repo": "r", "sha256": strings.Repeat("a", 64)}
		for k, v := range extra {
			m[k] = v
		}
		return m
	}

	t.Run("offset_past_size_refused", func(t *testing.T) {
		sockDir, err := os.MkdirTemp("/tmp", "fab-off-")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.RemoveAll(sockDir) })
		sock := filepath.Join(sockDir, "fabd.sock")
		ln, err := net.Listen("unix", sock)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { ln.Close() })
		var calls atomic.Int32
		go func() {
			for {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				calls.Add(1)
				go func(conn net.Conn) {
					defer conn.Close()
					_, _ = readDoc(conn)
					_ = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": 1})
					_, _ = readDoc(conn)
					_ = proto.WriteFrame(conn, map[string]any{"ok": true, "have": 10})
				}(c)
			}
		}()
		tok := "t"
		b := &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
		err = sendBlobs(b, scope, blobs, []string{"digA"}, 4, true, map[string]int64{"digA": 999})
		if err == nil {
			t.Fatalf("sendBlobs accepted server offset 999 > size 10 (calls=%d)", calls.Load())
		}
		if calls.Load() != 0 {
			t.Fatalf("sendBlobs sent %d network calls for invalid offset 999 > size 10; want 0", calls.Load())
		}
	})

	// Two jobs with the same input at once: the second is told every byte is there while the first is at its checksum.
	t.Run("offset_at_size_sends_the_last_byte_again", func(t *testing.T) {
		sockDir, err := os.MkdirTemp("/tmp", "fab-full-")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.RemoveAll(sockDir) })
		ln, err := net.Listen("unix", filepath.Join(sockDir, "fabd.sock"))
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { ln.Close() })
		asked := make(chan map[string]any, 1)
		sent := make(chan string, 1)
		go func() {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			defer conn.Close()
			_, _ = readDoc(conn)
			_ = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": 1})
			doc, _ := readDoc(conn)
			asked <- doc
			buf := make([]byte, 4)
			n, _ := conn.Read(buf)
			sent <- string(buf[:n])
			_ = proto.WriteFrame(conn, map[string]any{"ok": true, "have": 10, "held": true})
		}()
		tok := "t"
		b := &Binding{Socket: filepath.Join(sockDir, "fabd.sock"), Token: &tok, Project: "p", Repo: "r"}
		if err := sendBlobs(b, scope, blobs, []string{"digA"}, 4, true, map[string]int64{"digA": 10}); err != nil {
			t.Fatalf("sendBlobs lost the job over a file fabd has whole: %v", err)
		}
		if doc := <-asked; NumInt(doc["offset"]) != 9 || NumInt(doc["length"]) != 1 {
			t.Fatalf("asked offset %v length %v, want the last byte of 10", doc["offset"], doc["length"])
		}
		if got := <-sent; got != "9" {
			t.Fatalf("sent %q, want the last byte", got)
		}
	})

	t.Run("stalled_ranged_have_refused", func(t *testing.T) {
		sockDir, err := os.MkdirTemp("/tmp", "fab-stall-")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.RemoveAll(sockDir) })
		sock := filepath.Join(sockDir, "fabd.sock")
		ln, err := net.Listen("unix", sock)
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { ln.Close() })
		var calls atomic.Int32
		go func() {
			for {
				c, err := ln.Accept()
				if err != nil {
					return
				}
				n := calls.Add(1)
				go func(conn net.Conn, num int32) {
					defer conn.Close()
					_, _ = readDoc(conn)
					_ = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": 1})
					_, _ = readDoc(conn)
					// Drain the 4-byte chunk.
					buf := make([]byte, 4)
					_, _ = conn.Read(buf)
					if num >= 5 {
						_ = proto.WriteFrame(conn, map[string]any{"ok": false, "error": "TEST_LOOP_CAP", "detail": "stalled"})
						return
					}
					// Reply with non-advancing have=0.
					_ = proto.WriteFrame(conn, map[string]any{"ok": true, "have": 0})
				}(c, n)
			}
		}()
		tok := "t"
		b := &Binding{Socket: sock, Token: &tok, Project: "p", Repo: "r"}
		err = sendBlobs(b, scope, blobs, []string{"digA"}, 4, true, map[string]int64{"digA": 0})
		if err == nil {
			t.Fatalf("sendBlobs succeeded on stalled server have=0")
		}
		if calls.Load() > 2 {
			t.Fatalf("sendBlobs looped %d times on non-advancing have=0 (err=%v)", calls.Load(), err)
		}
	})

	t.Run("unknown_digest_in_batch_refused", func(t *testing.T) {
		tok := "t"
		b := &Binding{Socket: filepath.Join(t.TempDir(), "unused.sock"), Token: &tok}
		err := sendBlobs(b, scope, blobs, []string{"digA", "unknownDigest"}, 1024, false, nil)
		if err == nil || !strings.Contains(err.Error(), "this DATA does not hold") {
			t.Fatalf("sendBlobs err = %v, want refusal naming unknownDigest not held by DATA", err)
		}
	})
}

func TestAudit17GitHelpersUseEndOfOptionsAndRejectNonPositiveMost(t *testing.T) {
	t.Parallel()
	repo := t.TempDir()
	runGit := func(args ...string) string {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", repo}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	runGit("init", "-q")
	for i := 0; i < 2; i++ {
		if err := os.WriteFile(filepath.Join(repo, "f.txt"), []byte(strings.Repeat("x", i+1)+"\n"), 0o600); err != nil {
			t.Fatal(err)
		}
		runGit("add", "f.txt")
		runGit("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "c")
	}
	head := runGit("rev-parse", "HEAD")

	// 1. AncestorsOf with dashed ref "--all" must NOT be interpreted as git rev-list --all flag.
	if got, err := AncestorsOf(repo, "--all", 4); err == nil {
		t.Fatalf("AncestorsOf accepted --all as a git flag and returned %v; want error", got)
	}

	// 2. AncestorsOf with most <= 0 must not panic on negative shift.
	func() {
		defer func() {
			if r := recover(); r != nil {
				t.Fatalf("AncestorsOf(repo, head, 0) panicked: %v", r)
			}
		}()
		got, err := AncestorsOf(repo, head, 0)
		if err != nil || len(got) != 0 {
			t.Fatalf("AncestorsOf(repo, head, 0) = (%v, %v), want ([], nil)", got, err)
		}
	}()

	// 3. ObjectsOf with dashed ref must treat it as an object name, not a git flag.
	if _, err := ObjectsOf(repo, "--abbrev=4"); err == nil {
		t.Fatalf("ObjectsOf accepted --abbrev=4 as a git flag")
	}
}
