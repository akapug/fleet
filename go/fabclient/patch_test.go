package fabclient

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// The gen3 oracle is tests/fabd/test_patch_snapshot.py (release d343085b0f08), class Patched: fab test --patch FILE runs a
// commit plus a patch as one commit the client makes, in a temporary index, stamped from REF.

func patchGit(t *testing.T, repo string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", repo}, args...)...)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v: %v\n%s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

func patchDiff(path, old, new string) []byte {
	return []byte("diff --git a/" + path + " b/" + path + "\n--- a/" + path + "\n+++ b/" + path + "\n@@ -1 +1 @@\n-" + old +
		"\n+" + new + "\n")
}

// patchRepo is Patched.setUp: a.txt and b.txt committed as base, then a.txt changed in a later commit.
func patchRepo(t *testing.T) (repo, base, baseTree string) {
	t.Helper()
	repo = t.TempDir()
	patchGit(t, repo, "init", "-q")
	patchGit(t, repo, "config", "user.name", "t")
	patchGit(t, repo, "config", "user.email", "t@example.invalid")
	for _, name := range []string{"a.txt", "b.txt"} {
		if err := os.WriteFile(filepath.Join(repo, name), []byte(name[:1]+"\n"), 0o644); err != nil {
			t.Fatal(err)
		}
	}
	patchGit(t, repo, "add", "a.txt", "b.txt")
	patchGit(t, repo, "commit", "-qm", "base")
	base, baseTree = patchGit(t, repo, "rev-parse", "HEAD"), patchGit(t, repo, "rev-parse", "HEAD^{tree}")
	if err := os.WriteFile(filepath.Join(repo, "a.txt"), []byte("a2\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	patchGit(t, repo, "commit", "-qam", "later")
	return repo, base, baseTree
}

func TestPatchedAppliesToRefAsOneCommitOnIt(t *testing.T) {
	repo, base, baseTree := patchRepo(t)
	tip, tree, from, err := Patched(repo, base[:12], patchDiff("a.txt", "a", "patched"))
	if err != nil {
		t.Fatal(err)
	}
	if from != base {
		t.Fatalf("REF resolves in full: base=%q want %q", from, base)
	}
	if tree == baseTree || patchGit(t, repo, "rev-parse", tip+"^{tree}") != tree {
		t.Fatalf("tree %q (base tree %q) is not the patched commit's", tree, baseTree)
	}
	if got := patchGit(t, repo, "rev-parse", tip+"^"); got != base {
		t.Fatalf("the commit sits on REF: parent %q want %q", got, base)
	}
	if a, b := patchGit(t, repo, "show", tip+":a.txt"), patchGit(t, repo, "show", tip+":b.txt"); a != "patched" || b != "b" {
		t.Fatalf("a.txt=%q b.txt=%q", a, b)
	}
	if msg := patchGit(t, repo, "log", "-1", "--format=%s", tip); !strings.Contains(msg, "fab patch snapshot of "+base) {
		t.Fatalf("message %q names no full base", msg)
	}
	stamp := "--format=%an %ae %aI %cn %ce %cI"
	if patchGit(t, repo, "log", "-1", stamp, tip) != patchGit(t, repo, "log", "-1", stamp, base) {
		t.Fatal("not stamped from REF")
	}
}

func TestPatchedFromSubdirectoryStillAppliesTheWholeDiff(t *testing.T) {
	repo, _, _ := patchRepo(t)
	sub := filepath.Join(repo, "sub")
	if err := os.Mkdir(sub, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(sub, "c.txt"), []byte("c\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	patchGit(t, repo, "add", "sub/c.txt")
	patchGit(t, repo, "commit", "-qm", "add nested file")
	base := patchGit(t, repo, "rev-parse", "HEAD")
	p := append(patchDiff("a.txt", "a2", "patched root"), patchDiff("sub/c.txt", "c", "patched sub")...)
	wantTip, wantTree, _, err := Patched(repo, base, p)
	if err != nil {
		t.Fatal(err)
	}
	if tip, tree, _, err := Patched(sub, base, p); err != nil || tip != wantTip || tree != wantTree {
		t.Fatalf("nested patch: %s/%s, %v; want %s/%s", tip, tree, err, wantTip, wantTree)
	}
}

func TestPatchedSameRefAndBytesAreTheSameCommit(t *testing.T) {
	repo, base, _ := patchRepo(t)
	p := patchDiff("a.txt", "a", "patched")
	tip1, _, _, err := Patched(repo, base, p)
	if err != nil {
		t.Fatal(err)
	}
	tip2, _, _, err := Patched(repo, base, bytes.Clone(p))
	if err != nil || tip2 != tip1 {
		t.Fatalf("same patch again: %q %v, want %q", tip2, err, tip1)
	}
	other, _, _, err := Patched(repo, base, patchDiff("b.txt", "b", "other"))
	if err != nil || other == tip1 {
		t.Fatalf("another patch: %q %v", other, err)
	}
}

func TestPatchedLeavesWorkingTreeAndRealIndexAsTheyWere(t *testing.T) {
	repo, _, _ := patchRepo(t)
	if err := os.WriteFile(filepath.Join(repo, "b.txt"), []byte("dirty\nstaged\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "new.txt"), []byte("untracked\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	patchGit(t, repo, "add", "b.txt")
	before := patchGit(t, repo, "status", "--porcelain", "--untracked-files=all")
	index := filepath.Join(patchGit(t, repo, "rev-parse", "--absolute-git-dir"), "index")
	beforeIndex, _ := os.ReadFile(index)
	tip, tree, _, err := Patched(repo, "HEAD", patchDiff("a.txt", "a2", "patched"))
	if err != nil {
		t.Fatal(err)
	}
	if afterIndex, _ := os.ReadFile(index); !bytes.Equal(afterIndex, beforeIndex) {
		t.Fatal("the checkout's own index was written")
	}
	if after := patchGit(t, repo, "status", "--porcelain", "--untracked-files=all"); after != before {
		t.Fatalf("status moved: %q -> %q", before, after)
	}
	if data, _ := os.ReadFile(filepath.Join(repo, "a.txt")); string(data) != "a2\n" {
		t.Fatalf("the patch reached the working tree: %q", data)
	}
	if got := patchGit(t, repo, "show", tip+":b.txt"); got != "b" {
		t.Fatalf("a dirty or staged file rode along: %q", got)
	}
	if names := patchGit(t, repo, "ls-tree", "--name-only", tree); names != "a.txt\nb.txt" {
		t.Fatalf("an untracked file rode along: %q", names)
	}
}

func TestPatchedRefusesWithGitsWordsEmptyAndNoChange(t *testing.T) {
	repo, base, _ := patchRepo(t)
	_, _, _, err := Patched(repo, base, patchDiff("a.txt", "zzz", "b"))
	if err == nil || !strings.Contains(err.Error(), "does not apply to "+base) ||
		!strings.Contains(err.Error(), "patch failed: a.txt:1") || !strings.Contains(err.Error(), "--ref") {
		t.Fatalf("a patch that does not apply: %v", err)
	}
	for _, p := range [][]byte{nil, []byte("\n  \n")} {
		if _, _, _, err := Patched(repo, base, p); err == nil || !strings.Contains(err.Error(), "is empty") {
			t.Fatalf("empty patch %q: %v", p, err)
		}
	}
	thereAndBack := append(patchDiff("a.txt", "a", "b"), patchDiff("a.txt", "b", "a")...)
	if _, _, _, err := Patched(repo, base, thereAndBack); err == nil || !strings.Contains(err.Error(), "changes nothing") {
		t.Fatalf("a patch that changes nothing: %v", err)
	}
}

func TestReadPatchUnreadableRefusesAndDashReadsStdin(t *testing.T) {
	if _, err := ReadPatch(filepath.Join(t.TempDir(), "missing.patch"), nil); err == nil ||
		!strings.Contains(err.Error(), "cannot be read") {
		t.Fatalf("missing file: %v", err)
	}
	p := patchDiff("a.txt", "a", "b")
	if got, err := ReadPatch("-", bytes.NewReader(p)); err != nil || !bytes.Equal(got, p) {
		t.Fatalf("stdin: %q %v", got, err)
	}
}

func TestPatchConflictNamesControlAndPushQualificationOnlyBesidePatch(t *testing.T) {
	for _, c := range []struct {
		words []string
		want  string
	}{
		{[]string{"--patch", "-", "--control", "main"}, "--control"},
		{[]string{"--push-qualification-json={}", "--patch=p"}, "--push-qualification-json"},
		{[]string{"--control", "main"}, ""},
		{[]string{"--patch", "p", "--", "--control"}, ""},
		{[]string{"--", "--patch", "p", "--control"}, ""},
	} {
		if got := PatchConflict(c.words); got != c.want {
			t.Fatalf("PatchConflict(%q) = %q, want %q", c.words, got, c.want)
		}
	}
}
