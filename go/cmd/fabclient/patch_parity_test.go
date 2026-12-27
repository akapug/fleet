package main

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/go/fabclient"
)


func patchLaunchRepo(t *testing.T) (repo, base, baseTree string) {
	t.Helper()
	repo, _ = initGitBranchRepo(t, "feat/patch-parity")
	run := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	if err := os.WriteFile(filepath.Join(repo, "a.txt"), []byte("a\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	run("add", "a.txt")
	run("commit", "-qm", "base")
	base, baseTree = run("rev-parse", "HEAD"), run("rev-parse", "HEAD^{tree}")
	if err := os.WriteFile(filepath.Join(repo, "a.txt"), []byte("a2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	run("commit", "-qam", "later")
	return repo, base, baseTree
}

func patchBytes(old, new string) []byte {
	return []byte("diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-" + old + "\n+" + new + "\n")
}

// withStdin runs f with os.Stdin reading data.
func withStdin(t *testing.T, data []byte, f func()) {
	t.Helper()
	path := filepath.Join(t.TempDir(), "stdin")
	if err := os.WriteFile(path, data, 0o600); err != nil {
		t.Fatal(err)
	}
	in, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer in.Close()
	orig := os.Stdin
	os.Stdin = in
	defer func() { os.Stdin = orig }()
	f()
}

func TestLaneDFabTestPatchParity(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, base, baseTree := patchLaunchRepo(t)

	// source.check answers each tip's tree from the repo itself, so the shipped tree is the patched commit's own.
	treeOf := func(tip string) string {
		out, err := exec.Command("git", "-C", repo, "rev-parse", tip+"^{tree}").Output()
		if err != nil {
			return ""
		}
		return strings.TrimSpace(string(out))
	}
	var mu sync.Mutex
	var ops []string
	var submits []map[string]any
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		defer mu.Unlock()
		ops = append(ops, fabclient.Str(req["op"]))
		switch req["op"] {
		case "source.check":
			return map[string]any{"ok": true, "held": true, "tree": treeOf(fabclient.Str(req["tip"]))}, true
		case "job.submit":
			submits = append(submits, req)
			return map[string]any{"ok": true, "job": "job_patch", "project_id": "demo", "state": "ACCEPTED"}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})
	reset := func() {
		mu.Lock()
		ops, submits = nil, nil
		mu.Unlock()
	}
	launch := func(stdin []byte, extra ...string) (int, string) {
		args := append([]string{"test", "--client-root", rootDir, "--repo", repo, "--detach", "--quiet"}, extra...)
		args = append(args, "--", "python3.14", "-m", "tests", "tests.x")
		var code int
		var stderr string
		withStdin(t, stdin, func() { code, _, stderr = captureRun(args) })
		return code, stderr
	}

	// stdin patch on --ref: the patched commit and its tree, with the command's own kind and argv (no bash -c wrapper).
	want, wantTree, _, err := fabclient.Patched(repo, base, patchBytes("a", "patched"))
	if err != nil {
		t.Fatal(err)
	}
	if code, stderr := launch(patchBytes("a", "patched"), "--ref", base, "--patch", "-", "--tree", wantTree); code != 0 {
		t.Fatalf("--patch - exit=%d stderr=%q", code, stderr)
	}
	if len(submits) != 1 {
		t.Fatalf("submits=%d ops=%v", len(submits), ops)
	}
	req := submits[0]
	if fabclient.Str(req["tip"]) != want || fabclient.Str(req["tree"]) != treeOf(want) || treeOf(want) != wantTree {
		t.Fatalf("submitted tip/tree %v/%v, want %s/%s", req["tip"], req["tree"], want, wantTree)
	}
	if req["kind"] != "TEST" || strings.Join(anyStrings(req["argv"]), " ") != "python3.14 -m tests tests.x" {
		t.Fatalf("kind=%v argv=%v", req["kind"], req["argv"])
	}
	stdinKey := fabclient.Str(req["supersede_key"])

	// a patch file on HEAD by default; another patch is another question (supersede key), the same patch the same one.
	path := filepath.Join(t.TempDir(), "p.diff")
	if err := os.WriteFile(path, patchBytes("a2", "patched"), 0o600); err != nil {
		t.Fatal(err)
	}
	reset()
	if code, stderr := launch(nil, "--patch", path); code != 0 {
		t.Fatalf("--patch FILE exit=%d stderr=%q", code, stderr)
	}
	head, _ := exec.Command("git", "-C", repo, "rev-parse", "HEAD").Output()
	parent, _ := exec.Command("git", "-C", repo, "rev-parse", fabclient.Str(submits[0]["tip"])+"^").Output()
	if strings.TrimSpace(string(parent)) != strings.TrimSpace(string(head)) {
		t.Fatalf("--patch FILE sits on %s, want HEAD %s", parent, head)
	}
	headKey := fabclient.Str(submits[0]["supersede_key"])
	if stdinKey == "" || headKey == "" || stdinKey == headKey {
		t.Fatalf("supersede keys %q / %q: a patched question must carry its own key", stdinKey, headKey)
	}
	reset()
	if code, _ := launch(patchBytes("a", "other"), "--ref", base, "--patch", "-"); code != 0 {
		t.Fatal("second patch refused")
	}
	if k := fabclient.Str(submits[0]["supersede_key"]); k == stdinKey {
		t.Fatalf("two different patches on one ref share supersede key %q", k)
	}

	// refusals launch nothing: no source shipped, no submit.
	for _, c := range []struct {
		stdin []byte
		argv  []string
		words string
	}{
		{patchBytes("zzz", "b"), []string{"--ref", base, "--patch", "-"}, "does not apply"},
		{nil, []string{"--ref", base, "--patch", "-"}, "is empty"},
		{nil, []string{"--ref", base, "--patch", filepath.Join(t.TempDir(), "missing")}, "cannot be read"},
		{patchBytes("a", "patched"), []string{"--ref", base, "--patch", "-", "--tree", baseTree}, "--tree names"},
		{patchBytes("a", "patched"), []string{"--ref", base, "--patch", "-", "--control", "main"}, "conflicts with --control"},
		{patchBytes("a", "patched"), []string{"--ref", base, "--patch", "-", "--push-qualification-json", "{}"},
			"conflicts with --push-qualification-json"},
	} {
		reset()
		code, stderr := launch(c.stdin, c.argv...)
		if code == 0 || !strings.Contains(stderr, c.words) {
			t.Fatalf("%s: exit=%d stderr=%q", c.words, code, stderr)
		}
		if len(submits) != 0 || slicesContains(ops, "source.put") {
			t.Fatalf("%s: launched something: ops=%v", c.words, ops)
		}
	}
}

func TestFabTestPatchRunsCargoInTheFolderThatHoldsItsManifest(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, _, _ := patchLaunchRepo(t)
	if err := os.Mkdir(filepath.Join(repo, "rust"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "rust", "Cargo.toml"), []byte("[workspace]\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{{"add", "rust"}, {"-c", "user.name=t", "-c", "user.email=t@example.invalid", "commit", "-qm", "rust"}} {
		cmd := exec.Command("git", append([]string{"-C", repo}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	var mu sync.Mutex
	var sent []string
	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		defer mu.Unlock()
		switch req["op"] {
		case "source.check":
			tree, _ := exec.Command("git", "-C", repo, "rev-parse", fabclient.Str(req["tip"])+"^{tree}").Output()
			return map[string]any{"ok": true, "held": true, "tree": strings.TrimSpace(string(tree))}, true
		case "job.submit":
			sent = anyStrings(req["argv"])
			return map[string]any{"ok": true, "job": "job_folder", "project_id": "demo", "state": "ACCEPTED"}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})
	path := filepath.Join(t.TempDir(), "p.diff")
	if err := os.WriteFile(path, patchBytes("a2", "patched"), 0o600); err != nil {
		t.Fatal(err)
	}
	code, _, stderr := captureRun([]string{"test", "--client-root", rootDir, "--repo", repo, "--detach", "--patch", path, "--", "cargo", "test", "-p", "a", "one name"})
	if got, want := strings.Join(sent, "|"), "sh|-c|cd rust && cargo test -p a 'one name'"; code != 0 || got != want || !strings.Contains(stderr, "runs in rust/") {
		t.Fatalf("exit=%d sent %q, want %q; stderr=%q", code, got, want, stderr)
	}
}

func anyStrings(v any) []string {
	list, _ := v.([]any)
	out := make([]string, 0, len(list))
	for _, x := range list {
		out = append(out, fabclient.Str(x))
	}
	return out
}

func slicesContains(list []string, want string) bool {
	for _, x := range list {
		if x == want {
			return true
		}
	}
	return false
}

func TestLaneDFabSourceRefusesLoudlyAndSendsNothing(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, _ := initGitBranchRepo(t, "feat/fab-source-parity")
	rootDir := filepath.Join(t.TempDir(), "client-root")
	srv := startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})
	sha := strings.Repeat("a", 40)
	for _, c := range []struct {
		flags []string
		words string
	}{
		{[]string{"--fab-source-repo", repo}, "needs --fab-source-repo, --fab-source-commit and --fab-source-tree together"},
		{[]string{"--fab-source-commit=" + sha, "--fab-source-tree", sha}, "together"},
		{[]string{"--fab-source-repo=", "--fab-source-commit", sha, "--fab-source-tree", sha}, "together"},
		{[]string{"--fab-source"}, "lays out no independent source"},
		{[]string{"--fab-source-repo", repo, "--fab-source-commit", sha, "--fab-source-tree", sha}, "nothing was sent"},
	} {
		args := append([]string{"test", "--client-root", rootDir, "--repo", repo, "--detach", "--quiet"}, c.flags...)
		code, _, stderr := captureRun(append(args, "--", "true"))
		if code == 0 || !strings.Contains(stderr, c.words) || strings.Contains(stderr, "unknown flag") {
			t.Fatalf("%v: exit=%d stderr=%q, want a refusal naming %q", c.flags, code, stderr, c.words)
		}
	}
	if n := srv.calls.Load(); n != 0 {
		t.Fatalf("a --fab-source call reached fabd %d times", n)
	}
}
