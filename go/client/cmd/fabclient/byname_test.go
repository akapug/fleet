package fabclient

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestFabTestNameWithPatchRunsTheTest(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo, _ := initGitBranchRepo(t, "feat/by-name")
	git := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		out, err := cmd.CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
		return string(out)
	}
	write := func(name, body string) {
		t.Helper()
		full := filepath.Join(repo, name)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	write("c/Cargo.toml", "[package]\nname = \"c\"\n")
	write("c/tests/door.rs", "#[test]\nfn stands_already() {}\n")
	git("add", ".")
	git("commit", "-qm", "base")
	write("c/tests/door.rs", "#[test]\nfn stands_already() {}\n#[test]\nfn comes_with_the_patch() {}\n")
	patch := filepath.Join(t.TempDir(), "red.patch")
	if err := os.WriteFile(patch, []byte(git("diff")), 0o600); err != nil {
		t.Fatal(err)
	}
	git("checkout", "-q", ".")

	var mu sync.Mutex
	var submits []map[string]any
	root := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, root, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		mu.Lock()
		defer mu.Unlock()
		switch req["op"] {
		case "source.check":
			out, _ := exec.Command("git", "-C", repo, "rev-parse", fabd.Str(req["tip"])+"^{tree}").Output()
			return map[string]any{"ok": true, "held": true, "tree": strings.TrimSpace(string(out))}, true
		case "job.submit":
			submits = append(submits, req)
			return map[string]any{"ok": true, "job": "job_name", "project_id": "demo", "state": "ACCEPTED"}, true
		}
		return map[string]any{"ok": false, "error": "UNKNOWN_OPERATION"}, true
	})
	launch := func(words ...string) (string, string) {
		t.Helper()
		submits = nil
		code, _, stderr := captureRun(append([]string{"test", "--client-root", root, "--repo", repo, "--detach", "--quiet"}, words...))
		if len(submits) != 1 {
			if code == 0 {
				t.Fatalf("%v: exit 0 and %d submits", words, len(submits))
			}
			return "", stderr
		}
		return strings.Join(anyStrings(submits[0]["argv"]), " "), stderr
	}
	const run = "cargo test --manifest-path c/Cargo.toml --test door -- "
	// The names first and the flags after them, as the two spent jobs were typed.
	for _, words := range [][]string{
		{"comes_with_the_patch", "stands_already", "--patch", patch, "--cores", "4"},
		{"--ref", "HEAD", "--patch", patch, "comes_with_the_patch"},
	} {
		if argv, stderr := launch(words...); !strings.Contains(argv, run+"comes_with_the_patch") {
			t.Errorf("%v: sent %q %s", words, argv, stderr)
		}
	}
	// The forms that work today stay as they are.
	for want, words := range map[string][]string{
		"sh -c cd c && cargo test -p c": {"--patch", patch, "--", "cargo", "test", "-p", "c"},
		"pytest -q tests":               {"--patch", patch, "pytest", "-q", "tests"},
		"true comes_from_shell":         {"--patch", patch, "true", "comes_from_shell"},
	} {
		if argv, stderr := launch(words...); argv != want {
			t.Errorf("%v: sent %q, want %q %s", words, argv, want, stderr)
		}
	}
	if argv, stderr := launch("no_such_test_here", "--patch", patch); argv != "" || !strings.Contains(stderr, "no job was sent") {
		t.Errorf("a name nothing has: sent %q %q", argv, stderr)
	}
}
