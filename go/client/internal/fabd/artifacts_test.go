package fabd

import (
	"os"
	"os/exec"
	"path/filepath"
	"sort"
	"strconv"
	"strings"
	"testing"
)

func runGit(t *testing.T, repo string, args ...string) string {
	t.Helper()
	out, err := exec.Command("git", append([]string{"-C", repo}, args...)...).CombinedOutput()
	if err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

func write(t *testing.T, path, body string) {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
}

func TestABuildThenATestShipsNoArtifact(t *testing.T) {
	repo := filepath.Join(t.TempDir(), "repo")
	runGit(t, filepath.Dir(repo), "init", "-q", repo)
	runGit(t, repo, "config", "user.name", "t")
	runGit(t, repo, "config", "user.email", "t@example.invalid")
	write(t, filepath.Join(repo, "a.txt"), "a\n")
	runGit(t, repo, "add", "a.txt")
	runGit(t, repo, "commit", "-qm", "a")
	head := runGit(t, repo, "rev-parse", "HEAD")

	// The build's fetch: its files, and the exclude line, written twice to prove it lands once.
	base := filepath.Join(repo, ArtifactBase)
	write(t, filepath.Join(base, "job_1", "out", "x"), "built\n")
	if !ExcludeArtifacts(base) || !ExcludeArtifacts(base) {
		t.Fatal("ExcludeArtifacts did not name the base in the checkout's info/exclude")
	}
	raw, err := os.ReadFile(runGit(t, repo, "rev-parse", "--path-format=absolute", "--git-path", "info/exclude"))
	if err != nil {
		t.Fatal(err)
	}
	if got := strings.Count(string(raw), "\n"+ExcludeLine+"\n"); got != 1 {
		t.Fatalf("exclude line written %d times:\n%s", got, raw)
	}
	if status := runGit(t, repo, "status", "--porcelain", "--untracked-files=all"); status != "" {
		t.Fatalf("git status shows the artifacts: %q", status)
	}
	tip, _, err := Snapshot(repo)
	if err != nil || tip != head {
		t.Fatalf("the test's snapshot is %q (err %v), want HEAD %s", tip, err, head)
	}

	// No exclude file at all, and a nested base: the snapshot's own pathspec still leaves them out.
	if err := os.Remove(runGit(t, repo, "rev-parse", "--path-format=absolute", "--git-path", "info/exclude")); err != nil {
		t.Fatal(err)
	}
	write(t, filepath.Join(repo, "sub", ArtifactBase, "job_2", "f"), "f\n")
	write(t, filepath.Join(repo, "dirty.txt"), "dirty\n")
	tip, tree, err := Snapshot(repo)
	if err != nil || tip == head {
		t.Fatalf("a dirty tree is its own commit: %q %v", tip, err)
	}
	names := strings.Split(runGit(t, repo, "ls-tree", "-r", "--name-only", tree), "\n")
	sort.Strings(names)
	if strings.Join(names, ",") != "a.txt,dirty.txt" {
		t.Fatalf("the snapshot carries %v", names)
	}
}

// A delivery takes its name once; the same bytes again are the same delivery, other bytes never replace it.
func TestPublishArtifactsNeverReplacesOtherBytes(t *testing.T) {
	base := t.TempDir()
	final := filepath.Join(base, "final")
	for i, c := range []struct {
		body string
		want bool
	}{{"x", true}, {"x", true}, {"y", false}} {
		tree := filepath.Join(base, "tree"+strconv.Itoa(i))
		write(t, filepath.Join(tree, "f"), c.body)
		if got := publishArtifacts(tree, final); got != c.want {
			t.Fatalf("delivery %d (%s): published %v, want %v", i, c.body, got, c.want)
		}
	}
}
