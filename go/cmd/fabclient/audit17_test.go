package main

import (
	"encoding/json"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet-gen5/go/fabclient"
)

func TestAudit17CmdTestRefUsesEndOfOptions(t *testing.T) {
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
	if err := os.WriteFile(filepath.Join(repo, "a.txt"), []byte("hi\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	runGit("add", "a.txt")
	runGit("-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "init")
	runGit("update-ref", "refs/tags/-audit17", "HEAD")
	tree := runGit("rev-parse", "HEAD^{tree}")

	sockDir, err := os.MkdirTemp("/tmp", "gen5-ref-")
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
	go func() {
		for {
			c, err := ln.Accept()
			if err != nil {
				return
			}
			go func(conn net.Conn) {
				defer conn.Close()
				var hello map[string]any
				if err := fabclient.ReadFrame(conn, &hello); err != nil {
					return
				}
				_ = fabclient.WriteFrame(conn, map[string]any{"ok": true, "proto": 1, "server": "test"})
				var req map[string]any
				if err := fabclient.ReadFrame(conn, &req); err != nil {
					return
				}
				switch req["op"] {
				case "source.check":
					_ = fabclient.WriteFrame(conn, map[string]any{"ok": true, "tree": tree, "origin": "store"})
				case "job.submit":
					rcpt, _ := json.Marshal(map[string]any{"outcome": "ACCEPTED", "receipt_id": "rcpt_1", "commit_seq": 1})
					_ = fabclient.WriteFrame(conn, map[string]any{
						"ok":         true,
						"job":        "job_0123456789abcdef01234567",
						"project_id": "p",
						"state":      "ACCEPTED",
						"receipt":    string(rcpt),
					})
				default:
					_ = fabclient.WriteFrame(conn, map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"})
				}
			}(c)
		}
	}()

	tokFile := filepath.Join(t.TempDir(), "tok")
	if err := os.WriteFile(tokFile, []byte("tok\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAB_HOME", t.TempDir())
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", sock)
	t.Setenv("FABD_TOKEN_FILE", tokFile)
	t.Setenv("FABD_PROJECT", "p")
	t.Setenv("FABD_REPO", "r")

	code := cmdTest([]string{"--detach", "--quiet", "--repo", repo, "--ref", "-audit17", "--", "true"})
	if code != 0 {
		t.Fatalf("cmdTest(--ref -audit17) exited %d, want 0 (git rev-parse must use --end-of-options)", code)
	}
}
