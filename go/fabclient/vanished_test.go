package fabclient

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// The clean filter of a.txt takes z.tmp away while git's add runs, after git has listed both.
func TestAFileGoneDuringTheAddIsReadAgain(t *testing.T) {
	for _, comesBack := range []bool{false, true} {
		repo := t.TempDir()
		run := func(args ...string) string {
			t.Helper()
			cmd := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@t"}, args...)...)
			cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
			out, err := cmd.CombinedOutput()
			if err != nil {
				t.Fatalf("git %v: %v %s", args, err, out)
			}
			return string(out)
		}
		put := func(name, text string) {
			t.Helper()
			if err := os.WriteFile(filepath.Join(repo, name), []byte(text), 0o644); err != nil {
				t.Fatal(err)
			}
		}
		run("init", "-q")
		run("commit", "-q", "--allow-empty", "-m", "seed")
		run("config", "filter.take.clean", "rm -f z.tmp; cat")
		put(".gitattributes", "a.txt filter=take\n")
		put("a.txt", "a\n")
		put("z.tmp", "z\n")
		var said []string
		_, tree, err := Snapshot(repo, Sending{Say: func(line string) {
			said = append(said, line)
			if comesBack {
				put("z.tmp", "z\n")
			}
		}})
		words := strings.Join(said, "\n")
		if !strings.Contains(words, `"z.tmp" went away`) {
			t.Fatalf("back=%v: the second read is not said: %q, %v", comesBack, words, err)
		}
		if comesBack {
			if err == nil || !strings.HasPrefix(err.Error(), "fab: git add failed: ") || !strings.Contains(err.Error(), "fab work claim NAME") {
				t.Fatalf("a folder that keeps changing: %v", err)
			}
			continue
		}
		if err != nil {
			t.Fatal(err)
		}
		if got := run("ls-tree", "--name-only", tree); got != ".gitattributes\na.txt\n" {
			t.Fatalf("sent %q", got)
		}
	}
}
