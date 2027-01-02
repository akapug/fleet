package fabd

import (
	"bytes"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)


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

func TestPatchedRefusalNamesTheHeaderAPathRefusedPatchNeeds(t *testing.T) {
	repo, base, _ := patchRepo(t)
	nested := filepath.Join(repo, "sub")
	if err := os.Mkdir(nested, 0o755); err != nil {
		t.Fatal(err)
	}
	// A file the tree holds under another folder, so a patch naming it from the top can be told which was meant.
	if err := os.WriteFile(filepath.Join(nested, "c.txt"), []byte("c\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	patchGit(t, repo, "add", "sub/c.txt")
	patchGit(t, repo, "commit", "-qm", "nested")
	base = patchGit(t, repo, "rev-parse", "HEAD")

	// The case itself: a diff made on two copies, whose paths are the copies' own.
	copies := t.TempDir()
	old, fresh := filepath.Join(copies, "c1.txt"), filepath.Join(copies, "c2.txt")
	if err := os.WriteFile(old, []byte("a\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(fresh, []byte("a changed\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	cmd := exec.Command("git", "--no-pager", "diff", "--no-index", old, fresh)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null")
	onCopies, _ := cmd.Output() // git diff --no-index exits 1 when the files differ
	if len(bytes.TrimSpace(onCopies)) == 0 {
		t.Fatal("git diff --no-index made no patch")
	}
	for name, p := range map[string][]byte{
		"made on copies":     onCopies,
		"a path not in tree": patchDiff("nowhere/c.txt", "c", "c changed"),
	} {
		_, _, _, err := Patched(repo, base, p)
		if err == nil {
			t.Fatalf("%s: the patch applied", name)
		}
		said := err.Error()
		if !strings.Contains(said, "diff --git a/PATH b/PATH") || !strings.Contains(said, "--- a/PATH") ||
			!strings.Contains(said, "+++ b/PATH") || !strings.Contains(said, "from the top of the repository") {
			t.Errorf("%s: the refusal says nothing of what a patch needs: %v", name, err)
		}
	}
	// One file of the tree ends with the name the patch gave: it is named, and nothing else is.
	if _, _, _, err := Patched(repo, base, patchDiff("c.txt", "zzz", "b")); err == nil ||
		!strings.Contains(err.Error(), "did you mean sub/c.txt?") {
		t.Errorf("the file the tree holds: %v", err)
	}
	// A patch that applies says nothing new.
	if _, _, _, err := Patched(repo, base, patchDiff("b.txt", "b", "patched")); err != nil {
		t.Fatalf("a patch that applies: %v", err)
	}
	// One whose paths are right but whose lines are not is a content mismatch, not a path: git's own words stay.
	if _, _, _, err := Patched(repo, base, patchDiff("a.txt", "zzz", "b")); err == nil ||
		strings.Contains(err.Error(), "from the top of the repository") {
		t.Errorf("a content mismatch is not a path: %v", err)
	}
}

func TestPatchedRefusalOnAHunklessPatchStillNamesItsFiles(t *testing.T) {
	repo, base, _ := patchRepo(t)
	nested := filepath.Join(repo, "sub")
	if err := os.Mkdir(nested, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(nested, "c.txt"), []byte("c\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	patchGit(t, repo, "add", "sub/c.txt")
	patchGit(t, repo, "commit", "-qm", "nested")
	base = patchGit(t, repo, "rev-parse", "HEAD")

	for name, p := range map[string][]byte{
		"a rename of a file the tree lacks":      []byte("diff --git a/ghost.txt b/new.txt\nsimilarity index 100%\nrename from ghost.txt\nrename to new.txt\n"),
		"a copy of a file the tree lacks":        []byte("diff --git a/ghost.txt b/copy.txt\nsimilarity index 100%\ncopy from ghost.txt\ncopy to copy.txt\n"),
		"a mode change of a file the tree lacks": []byte("diff --git a/ghost.sh b/ghost.sh\nold mode 100644\nnew mode 100755\n"),
	} {
		if _, _, _, err := Patched(repo, base, p); err == nil ||
			!strings.Contains(err.Error(), "from the top of the repository") {
			t.Errorf("%s: the refusal names nothing a patch needs: %v", name, err)
		}
	}
	// The renamed file under another folder: the one file ending with the name is told.
	rename := []byte("diff --git a/c.txt b/x.txt\nsimilarity index 100%\nrename from c.txt\nrename to x.txt\n")
	if _, _, _, err := Patched(repo, base, rename); err == nil ||
		!strings.Contains(err.Error(), "did you mean sub/c.txt?") {
		t.Errorf("a rename whose source the tree holds nested: %v", err)
	}
	// A rename that applies still makes its commit, old name gone.
	good := []byte("diff --git a/b.txt b/renamed.txt\nsimilarity index 100%\nrename from b.txt\nrename to renamed.txt\n")
	_, tree, _, err := Patched(repo, base, good)
	if err != nil {
		t.Fatalf("a rename that applies: %v", err)
	}
	if got := patchGit(t, repo, "ls-tree", "-r", "--name-only", tree); !strings.Contains(got, "renamed.txt") {
		t.Fatalf("the rename's tree lost the new name: %q", got)
	} else {
		for _, name := range strings.Split(got, "\n") {
			if name == "b.txt" {
				t.Fatalf("the rename's tree kept the old name: %q", got)
			}
		}
	}
}

// A content mismatch is git already naming the path, so the "paths from the top" line is noise there — whether the file
// whose name carries a space (a `diff --git` split on the first space would garble it) or a new file sits beside the
// mismatch in the same patch.
func TestPatchedRefusalSaysNothingNewOnAContentMismatch(t *testing.T) {
	repo, base, _ := patchRepo(t)
	if err := os.WriteFile(filepath.Join(repo, "my file.txt"), []byte("c\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	patchGit(t, repo, "add", "my file.txt")
	patchGit(t, repo, "commit", "-qm", "space file")
	base = patchGit(t, repo, "rev-parse", "HEAD")
	for name, p := range map[string][]byte{
		"a file whose name carries a space": []byte("diff --git a/my file.txt b/my file.txt\n--- a/my file.txt\n+++ b/my file.txt\n@@ -1 +1 @@\n-zzz\n-b\n"),
		"a new file beside the mismatch":    append(patchDiff("a.txt", "zzz", "b"), []byte("diff --git a/new.txt b/new.txt\nnew file mode 100644\n--- /dev/null\n+++ b/new.txt\n@@ -0,0 +1 @@\n+new\n")...),
	} {
		if _, _, _, err := Patched(repo, base, p); err == nil || strings.Contains(err.Error(), "from the top of the repository") {
			t.Errorf("%s: a content mismatch says nothing new: %v", name, err)
		}
	}
}

// The "did you mean" hint names a file only when exactly one of the tree's files ends with the name the patch gave:
// two or more (src/lib.rs in a crate of many) name none, rather than a wrong one.
func TestPatchedDidYouMeanNamesAFileOnlyWhenExactlyOneEndsWithTheName(t *testing.T) {
	repo := t.TempDir()
	patchGit(t, repo, "init", "-q")
	patchGit(t, repo, "config", "user.name", "t")
	patchGit(t, repo, "config", "user.email", "t@example.invalid")
	// One folder holds deep.txt, so the tree's only file ending with the name is x/deep.txt.
	if err := os.MkdirAll(filepath.Join(repo, "x"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(repo, "x", "deep.txt"), []byte("x\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	patchGit(t, repo, "add", "x/deep.txt")
	patchGit(t, repo, "commit", "-qm", "one ending")
	oneBase := patchGit(t, repo, "rev-parse", "HEAD")
	if _, _, _, err := Patched(repo, oneBase, patchDiff("deep.txt", "zzz", "b")); err == nil ||
		!strings.Contains(err.Error(), "did you mean x/deep.txt?") {
		t.Errorf("one ending: %v", err)
	}
	// Three files end with the name: none is named, and the cure line still says what a patch needs.
	for _, dir := range []string{"y", "z"} {
		if err := os.MkdirAll(filepath.Join(repo, dir), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(repo, dir, "deep.txt"), []byte(dir+"\n"), 0o644); err != nil {
			t.Fatal(err)
		}
		patchGit(t, repo, "add", dir+"/deep.txt")
	}
	patchGit(t, repo, "commit", "-qm", "three endings")
	manyBase := patchGit(t, repo, "rev-parse", "HEAD")
	if _, _, _, err := Patched(repo, manyBase, patchDiff("deep.txt", "zzz", "b")); err == nil ||
		strings.Contains(err.Error(), "did you mean") ||
		!strings.Contains(err.Error(), "from the top of the repository") {
		t.Errorf("three endings: %v", err)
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

func TestPatchConflictNamesPushQualificationOnlyBesidePatch(t *testing.T) {
	for _, c := range []struct {
		words []string
		want  string
	}{
		{[]string{"--push-qualification-json={}", "--patch=p"}, "--push-qualification-json"},
		{[]string{"--state", "receipts"}, ""},
		{[]string{"--patch", "p", "--", "--push-qualification-json"}, ""},
		{[]string{"--", "--patch", "p", "--push-qualification-json"}, ""},
	} {
		if got := PatchConflict(c.words); got != c.want {
			t.Fatalf("PatchConflict(%q) = %q, want %q", c.words, got, c.want)
		}
	}
}

// DRAFT, red until it is so: a diff kept by a program that trims text has lost its last newline, or its last blank
// line too, and git calls it corrupt. It is the same patch, and is applied as one.
func TestAPatchTrimmedAtItsEndIsTheSamePatch(t *testing.T) {
	repo, base, _ := patchRepo(t)
	var lines []string
	for _, word := range []string{"one", "two", "three", "", "five", "six"} {
		lines = append(lines, word)
	}
	path := filepath.Join(repo, "c.txt")
	if err := os.WriteFile(path, []byte(strings.Join(lines, "\n")+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	patchGit(t, repo, "add", "c.txt")
	patchGit(t, repo, "commit", "-qm", "c")
	base = patchGit(t, repo, "rev-parse", "HEAD")
	// The change is on the first line, so the diff's last line of context is the blank one: " " and nothing else.
	whole := []byte("diff --git a/c.txt b/c.txt\n--- a/c.txt\n+++ b/c.txt\n@@ -1,4 +1,4 @@\n-one\n+ONE\n two\n three\n \n")
	_, want, _, err := Patched(repo, base, whole)
	if err != nil {
		t.Fatalf("the whole patch: %v", err)
	}
	for name, cut := range map[string][]byte{
		"the last newline gone":                  bytes.TrimSuffix(whole, []byte("\n")),
		"trimmed whole: the blank line gone too": bytes.TrimSpace(whole),
		"trimmed, and a newline put behind":      append(bytes.TrimSpace(whole), '\n'),
	} {
		if _, tree, _, err := Patched(repo, base, cut); err != nil || tree != want {
			t.Errorf("%s: tree %q want %q: %v", name, tree, want, err)
		}
	}
	// A trimmed patch made on another commit says what is wrong with it: its lines do not stand there. "corrupt" sends the
	// caller to its own file, which is whole.
	other := bytes.TrimSpace(bytes.ReplaceAll(whole, []byte("two"), []byte("zwei")))
	_, _, _, err = Patched(repo, base, other)
	if err == nil || !strings.Contains(err.Error(), "patch failed: c.txt:1") || strings.Contains(err.Error(), "corrupt") {
		t.Errorf("a trimmed patch of another commit: %v", err)
	}
	// Text that is no patch stays git's own words.
	if _, _, _, err = Patched(repo, base, []byte("not a patch")); err == nil || !strings.Contains(err.Error(), "does not apply to") {
		t.Errorf("no patch at all: %v", err)
	}
}
