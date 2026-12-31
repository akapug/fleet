package main

import (
	"bytes"
	"encoding/json"
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestFabLandIsGone(t *testing.T) {
	tip := strings.Repeat("a", 40)
	for _, argv := range [][]string{
		{"land", "--tip", tip},
		{"land", "--ref", "HEAD"},
		{"land", "--tip", tip, "--dry-run"},
		{"land", "status", "op_1"},
		{"land", "resume", "op_1", "--key", "k1"},
		{"land", "log"},
		{"land", "--branches"},
		{"derive", "status", "op_1"},
	} {
		code, out, errout := captureStdoutStderr(t, func() int { return run(argv) })
		if code != fabd.ExitRefused || strings.TrimSpace(errout) != "gone: use fleet land enter" || out != "" {
			t.Errorf("%v: exit=%d out=%q err=%q; want exit 2, err=%q", argv, code, out, errout, "gone: use fleet land enter")
		}
	}
	code, out, errout := captureStdoutStderr(t, func() int { return run([]string{"land", "--help"}) })
	if code != 0 || strings.TrimSpace(out) != "gone: use fleet land enter" || errout != "" {
		t.Errorf("land --help: exit=%d out=%q err=%q", code, out, errout)
	}
}

func TestRunAgreementPublishCarriesTheSignedRecord(t *testing.T) {
	var seen map[string]any
	setupEnv(t, func(op string, fields map[string]any) map[string]any {
		seen = fields
		return map[string]any{"ok": true, "state": "AGREED", "tip": "abc", "agreement_ref": map[string]any{"id": "a1"}, "replayed": false}
	})
	file := filepath.Join(t.TempDir(), "ag.json")
	os.WriteFile(file, []byte(`{"record":"{\"v\":1}","signature":"-----BEGIN SSH SIGNATURE-----\n"}`), 0o600)
	if code := run([]string{"agreement", "publish", "--file", file}); code != 0 {
		t.Fatalf("fab agreement publish exit = %d", code)
	}
	if seen["record"] != `{"v":1}` || !strings.HasPrefix(seen["signature"].(string), "-----BEGIN SSH SIGNATURE-----") {
		t.Fatalf("agreement fields = %v", seen)
	}
	if code := run([]string{"agreement", "publish", "--file", file, "--repo-id", "repo_override"}); code != 0 {
		t.Fatalf("fab agreement publish --repo-id exit = %d", code)
	}
	if seen["repo"] != "repo_override" {
		t.Fatalf("agreement --repo-id fields = %v", seen)
	}
}

func TestAgreementPublishRefusalNamesFormat(t *testing.T) {
	setupEnv(t, func(op string, fields map[string]any) map[string]any { return map[string]any{"ok": true} })
	file := filepath.Join(t.TempDir(), "bad.json")
	os.WriteFile(file, []byte(`{"record":""}`), 0o600)
	code, _, errout := captureStdoutStderr(t, func() int { return run([]string{"agreement", "publish", "--file", file}) })
	if code != 1 || !strings.Contains(errout, "lacks a non-empty") || !strings.Contains(errout, "SSHSIG") {
		t.Fatalf("bad agreement: exit=%d err=%q", code, errout)
	}
	// Verify JSON decode stays valid for well-formed agreement file test helpers.
	var doc map[string]any
	if err := json.Unmarshal([]byte(`{"ok":true}`), &doc); err != nil {
		t.Fatal(err)
	}
}

func captureStdout(t *testing.T, argv []string) (string, int) {
	t.Helper()
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	saved := os.Stdout
	os.Stdout = w
	code := run(argv)
	w.Close()
	os.Stdout = saved
	var buf bytes.Buffer
	io.Copy(&buf, r)
	r.Close()
	return buf.String(), code
}
