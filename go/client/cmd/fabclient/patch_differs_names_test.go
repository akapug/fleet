package fabclient

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestFabTestPatchSaysWhichFilesDifferAndNamesThem(t *testing.T) {
	t.Setenv("FAB_HOME", t.TempDir())
	repo := t.TempDir()
	git := func(args ...string) {
		t.Helper()
		cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v\n%s", args, err, out)
		}
	}
	write := func(path, text string) {
		t.Helper()
		full := filepath.Join(repo, path)
		if err := os.MkdirAll(filepath.Dir(full), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(full, []byte(text), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	git("init", "-q", "-b", "feat/patch-differs")
	write("a.txt", "a\n")
	write("deep/b.txt", "b\n")
	git("add", "a.txt", "deep/b.txt")
	git("commit", "-qm", "base")

	rootDir := filepath.Join(t.TempDir(), "client-root")
	startFakeServer(t, rootDir, "demo", "repo", func(_ net.Conn, req map[string]any) (map[string]any, bool) {
		if req["op"] == "source.check" {
			out, _ := exec.Command("git", "-C", repo, "rev-parse", fabd.Str(req["tip"])+"^{tree}").Output()
			return map[string]any{"ok": true, "held": true, "tree": strings.TrimSpace(string(out))}, true
		}
		return map[string]any{"ok": true, "job": "job_differs", "project_id": "demo", "state": "ACCEPTED"}, true
	})
	// Not --quiet: the sentence is for the person watching the run.
	launch := func() string {
		args := []string{"test", "--client-root", rootDir, "--repo", repo, "--detach", "--patch", "-",
			"--", "python3.14", "-m", "tests", "tests.x"}
		var code int
		var stderr string
		withStdin(t, []byte(twoFiles), func() { code, _, stderr = captureRun(args) })
		if code != 0 {
			t.Fatalf("--patch exit=%d stderr=%q", code, stderr)
		}
		return stderr
	}

	// A file further in than the patch's own, and more of it in the folder than the job tests.
	write("a.txt", "patched\n")
	write("deep/b.txt", "patched b\n"+strings.Repeat("more\n", 27))
	stderr := launch()
	if !strings.Contains(stderr, "differ from what this job tests") || !strings.Contains(stderr, "deep/b.txt") ||
		strings.Contains(stderr, "are not in this job") {
		t.Fatalf("the run did not name the file that differs: stderr=%q", stderr)
	}

	// A folder that reads as the job does: nothing said about differing files.
	write("a.txt", "patched\n")
	write("deep/b.txt", "patched b\n")
	if stderr := launch(); strings.Contains(stderr, "differ from what this job tests") {
		t.Fatalf("a folder equal to the job was told it differs: stderr=%q", stderr)
	}
}

// twoFiles edits both files of the repo above in one patch.
const twoFiles = `diff --git a/a.txt b/a.txt
--- a/a.txt
+++ b/a.txt
@@ -1 +1 @@
-a
+patched
diff --git a/deep/b.txt b/deep/b.txt
--- a/deep/b.txt
+++ b/deep/b.txt
@@ -1 +1 @@
-b
+patched b
`
