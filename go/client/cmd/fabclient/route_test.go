package fabclient

import (
	"bytes"
	"encoding/json"
	"io"
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/proto"
)

func captureRouted(args []string) (int, string, string) {
	origOut, origErr := os.Stdout, os.Stderr
	rOut, wOut, _ := os.Pipe()
	rErr, wErr, _ := os.Pipe()
	os.Stdout, os.Stderr = wOut, wErr

	var outBuf, errBuf bytes.Buffer
	var wg sync.WaitGroup
	wg.Add(2)
	go func() {
		defer wg.Done()
		_, _ = io.Copy(&outBuf, rOut)
	}()
	go func() {
		defer wg.Done()
		_, _ = io.Copy(&errBuf, rErr)
	}()

	code := runRouted(args)

	_ = wOut.Close()
	_ = wErr.Close()
	wg.Wait()
	_ = rOut.Close()
	_ = rErr.Close()
	os.Stdout, os.Stderr = origOut, origErr
	return code, outBuf.String(), errBuf.String()
}

func startRouteStub(t *testing.T, handler func(op string, req map[string]any) map[string]any) string {
	t.Helper()
	dir, err := os.MkdirTemp("/tmp", "fab-cmd-route-")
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
				var hello map[string]any
				if err := proto.ReadFrame(conn, &hello); err != nil {
					return
				}
				_ = proto.WriteFrame(conn, map[string]any{"ok": true, "proto": fabd.Proto, "server": "route-stub"})
				var req map[string]any
				if err := proto.ReadFrame(conn, &req); err != nil {
					return
				}
				op, _ := req["op"].(string)
				reply := handler(op, req)
				if reply == nil {
					reply = map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "unhandled"}
				}
				_ = proto.WriteFrame(conn, reply)
			}(c)
		}
	}()
	return sock
}

func writeStubFile(t *testing.T, path, body string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestRunRoutedUnboundVerbsEndToEnd(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FAB_HOME", "")
	t.Setenv("MELD_HOME", "")
	t.Setenv("HOME", home)
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")
	t.Setenv("FABD_PROJECT", "")
	t.Setenv("FABD_REPO", "")

	gitBin, err := exec.LookPath("git")
	if err != nil {
		t.Skip("no git")
	}
	checkout := filepath.Join(t.TempDir(), "proj")
	cmd := exec.Command(gitBin, "init", "-q", checkout)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("git init: %v %s", err, out)
	}
	outside := t.TempDir()

	jobID := "job_112233445566778899aabbcc"
	var rpcCount atomic.Int32
	sock := startRouteStub(t, func(op string, req map[string]any) map[string]any {
		rpcCount.Add(1)
		switch op {
		case "node.list":
			return map[string]any{"ok": true, "nodes": []any{map[string]any{"name": "n003"}}}
		case "capacity.read":
			return map[string]any{"ok": true, "nodes": []any{map[string]any{"host": "n003", "state": "UP"}}, "queued": []any{}}
		case "whoami":
			return map[string]any{"ok": true, "principal": "proj-client"}
		case "job.get":
			if req["job"] == jobID {
				return map[string]any{"ok": true, "job": map[string]any{"id": jobID, "state": "SUCCEEDED"}}
			}
		}
		return map[string]any{"ok": false, "error": "NOT_FOUND", "detail": "not found"}
	})
	token := filepath.Join(t.TempDir(), "token")
	writeStubFile(t, token, "secret\n")

	own := filepath.Join(home, "proj", "fabd-client")
	box := filepath.Join(home, "_global", "fabd-client")
	conf, _ := json.Marshal(map[string]string{"socket": sock, "token_file": token, "project": "proj", "repo": "proj"})
	writeStubFile(t, filepath.Join(own, "fabd-client.json"), string(conf))
	writeStubFile(t, filepath.Join(box, "fabd-client.json"), string(conf))
	registry, _ := json.Marshal(map[string]any{
		"projects": map[string]any{
			"proj": map[string]any{"name": "proj", "path": checkout, "kind": "git"},
		},
	})
	writeStubFile(t, filepath.Join(home, "_global", "registry.json"), string(registry))

	origWD, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chdir(origWD) })

	// Unbound `nodes` (human table & `--json`) and `capacity` from outside resolve through box root.
	if err := os.Chdir(outside); err != nil {
		t.Fatal(err)
	}
	code, out, stderr := captureRouted([]string{"nodes"})
	if code != 0 || !strings.Contains(out, "NODE") || !strings.Contains(out, "n003") {
		t.Fatalf("unbound nodes: code=%d out=%q err=%q", code, out, stderr)
	}
	code, out, stderr = captureRouted([]string{"nodes", "--json"})
	if code != 0 || !strings.Contains(out, `"n003"`) {
		t.Fatalf("unbound nodes --json: code=%d out=%q err=%q", code, out, stderr)
	}
	code, out, stderr = captureRouted([]string{"capacity", "--json"})
	if code != 0 || !strings.HasPrefix(strings.TrimSpace(out), "{") || !strings.Contains(out, `"n003"`) {
		t.Fatalf("unbound capacity: code=%d out=%q err=%q", code, out, stderr)
	}

	// Unbound `job get` from outside locates holding root via probe and caches it.
	code, out, stderr = captureRouted([]string{"job", "get", jobID})
	if code != 0 || !strings.Contains(out, `"SUCCEEDED"`) {
		t.Fatalf("unbound job get: code=%d out=%q err=%q", code, out, stderr)
	}

	// Unbound `whoami` from registered checkout resolves own root.
	if err := os.Chdir(checkout); err != nil {
		t.Fatal(err)
	}
	code, out, stderr = captureRouted([]string{"whoami"})
	if code != 0 || !strings.Contains(out, `"proj-client"`) {
		t.Fatalf("unbound whoami: code=%d out=%q err=%q", code, out, stderr)
	}

	// Partial env refuses with exit 2 and sends ZERO RPCs.
	before := rpcCount.Load()
	t.Setenv("FABD_PROJECT", "proj")
	code, _, stderr = captureRouted([]string{"nodes"})
	if code != 2 || !strings.Contains(stderr, "FABD_PROJECT is set with no FABD_CLIENT_ROOT or FABD_SOCKET") {
		t.Fatalf("partial env: code=%d err=%q", code, stderr)
	}
	if rpcCount.Load() != before {
		t.Fatalf("partial env sent %d RPCs", rpcCount.Load()-before)
	}
}

func TestNormalizeRoutedLineAliases(t *testing.T) {
	if got := strings.Join(normalizeRoutedLine([]string{"build", "--", "make"}), " "); got != "test --kind CARGO_BUILD -- make" {
		t.Fatalf("build alias = %q", got)
	}
	if got := strings.Join(normalizeRoutedLine([]string{"run", "--", "make"}), " "); got != "test --kind BUILD -- make" {
		t.Fatalf("run alias = %q", got)
	}
	if got := strings.Join(normalizeRoutedLine([]string{"build", "--kind", "CUSTOM", "--", "make"}), " "); got != "test --kind CUSTOM -- make" {
		t.Fatalf("build explicit kind = %q", got)
	}
	if got := strings.Join(normalizeRoutedLine([]string{"capacity", "--json"}), " "); got != "capacity --json" {
		t.Fatalf("capacity verb = %q", got)
	}
}
