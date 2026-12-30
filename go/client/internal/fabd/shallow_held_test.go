package fabd


import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"strconv"
)

func gitT(t *testing.T, dir string, args ...string) string {
	t.Helper()
	cmd := exec.Command("git", append([]string{"-C", dir}, args...)...)
	cmd.Env = append(os.Environ(),
		"GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1",
		"GIT_AUTHOR_NAME=test", "GIT_AUTHOR_EMAIL=test@example.com",
		"GIT_COMMITTER_NAME=test", "GIT_COMMITTER_EMAIL=test@example.com")
	out, err := cmd.CombinedOutput()
	if err != nil {
		t.Fatalf("git %v: %v: %s", args, err, out)
	}
	return strings.TrimSpace(string(out))
}

func commitFile(t *testing.T, dir, name, body string) {
	t.Helper()
	if err := os.WriteFile(filepath.Join(dir, name), []byte(body), 0o644); err != nil {
		t.Fatal(err)
	}
	gitT(t, dir, "add", name)
	gitT(t, dir, "commit", "-qm", name)
}

// origin with two commits; a file:// shallow clone of it (depth needs the transport, not --local).
func shallowPair(t *testing.T) (full, shallow, tip, tree string) {
	t.Helper()
	base := t.TempDir()
	origin := filepath.Join(base, "origin")
	if err := os.MkdirAll(origin, 0o755); err != nil {
		t.Fatal(err)
	}
	gitT(t, origin, "init", "-qb", "main")
	commitFile(t, origin, "a.txt", "a\n")
	commitFile(t, origin, "b.txt", "b\n")
	shallow = filepath.Join(base, "shallow")
	cmd := exec.Command("git", "clone", "-q", "--depth", "1", "file://"+origin, shallow)
	cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Fatalf("shallow clone: %v: %s", err, out)
	}
	if got := gitT(t, shallow, "rev-parse", "--is-shallow-repository"); got != "true" {
		t.Fatalf("clone is not shallow: %s", got)
	}
	return origin, shallow, gitT(t, shallow, "rev-parse", "HEAD"), gitT(t, shallow, "rev-parse", "HEAD^{tree}")
}

func TestAShallowCheckoutsTipFabdHoldsShipsAsItself(t *testing.T) {
	full, shallow, tip, tree := shallowPair(t)

	// A full checkout asks fabd nothing and ships its tip.
	asked := false
	got, err := ShallowSafe(full, tip, tree, func(string) (bool, error) { asked = true; return false, nil })
	if err != nil || got != tip || asked {
		t.Fatalf("full checkout: got %q err %v asked %v, want tip %q unasked", got, err, asked, tip)
	}

	// A shallow checkout's tip fabd holds ships as itself.
	got, err = ShallowSafe(shallow, tip, tree, func(gotTip string) (bool, error) {
		if gotTip != tip {
			t.Fatalf("held asked about %q, want the tip %q", gotTip, tip)
		}
		return true, nil
	})
	if err != nil || got != tip {
		t.Fatalf("held tip: got %q err %v, want the tip %q", got, err, tip)
	}

	// A clean checkout takes HEAD by itself and writes nothing, so one the caller may not write still ships.
	if got, gotTree, err := Snapshot(shallow); err != nil || got != tip || gotTree != tree {
		t.Fatalf("clean: got %q %q err %v, want %q %q", got, gotTree, err, tip, tree)
	}

	// Every loose object goes, so the tree object a snapshot of HEAD's own tree would write is not there already.
	readonly := func() {
		t.Helper()
		gitT(t, shallow, "gc", "-q", "--prune=now")
		for _, dir := range []string{".git/objects", ".git/objects/info", ".git/objects/pack"} {
			at := filepath.Join(shallow, dir)
			if err := os.Chmod(at, 0o555); err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { os.Chmod(at, 0o755) })
		}
	}

	// One fabd lacks ships the parentless snapshot, stamped as the tip is.
	for name, held := range map[string]func(string) (bool, error){
		"lacks":     func(string) (bool, error) { return false, nil },
		"no answer": func(string) (bool, error) { return false, errors.New("fabd unreachable") },
	} {
		got, err := ShallowSafe(shallow, tip, tree, held)
		if err != nil {
			t.Fatalf("%s: %v", name, err)
		}
		if got == tip || got == "" {
			t.Fatalf("%s: shipped the tip itself %q, want the snapshot", name, got)
		}
		if parents := gitT(t, shallow, "rev-list", "--parents", "-n", "1", got); len(strings.Fields(parents)) != 1 {
			t.Fatalf("%s: snapshot %q is not parentless: %q", name, got, parents)
		}
		if msg := gitT(t, shallow, "log", "-1", "--format=%s", got); !strings.HasPrefix(msg, "fab snapshot of ") || !strings.Contains(msg, "from a shallow checkout") {
			t.Fatalf("%s: snapshot message %q", name, msg)
		}
	}

	scratch := t.TempDir()
	for i := 1; i <= 60; i++ {
		commitFile(t, shallow, "fill"+strconv.Itoa(i)+".txt", strings.Repeat("x", 4096)+"\n")
	}
	box := filepath.Join(scratch, "box.git")
	gitT(t, filepath.Dir(box), "init", "-q", "--bare", box)
	// held answers for the tips the box pins, the way fabd's held_tips answers ShipSource.
	pinned := map[string]bool{}
	ship := func(parent ...string) int64 {
		t.Helper()
		tip, tree, err := Snapshot(shallow)
		if err != nil {
			t.Fatal(err)
		}
		held := func(got string) (bool, error) { return pinned[got], nil }
		safe, err := ShallowSafe(shallow, tip, tree, held, parent...)
		if err != nil {
			t.Fatal(err)
		}
		gitT(t, shallow, "update-ref", "--", "refs/fabc/"+safe, safe)
		bundle := filepath.Join(scratch, safe+".bundle")
		args := []string{"bundle", "create", "--quiet", bundle, "refs/fabc/" + safe}
		for _, p := range parent {
			args = append(args, "^"+p)
		}
		gitT(t, shallow, args...)
		gitT(t, box, "bundle", "unbundle", bundle)
		pinned[safe] = true
		info, err := os.Stat(bundle)
		if err != nil {
			t.Fatal(err)
		}
		if info.Size() >= 1<<20 {
			t.Fatalf("a job from a shallow checkout sent %d bytes, want under 1 MB", info.Size())
		}
		return info.Size()
	}
	whole := ship()
	if err := os.WriteFile(filepath.Join(shallow, "fill1.txt"), []byte("changed\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	first := gitT(t, shallow, "for-each-ref", "--format=%(objectname)", "--sort=-committerdate", "refs/fabc/")
	delta := ship(strings.TrimSpace(first))
	if delta >= whole {
		t.Fatalf("the second job sent %d bytes, the first sent %d: nothing was left out", delta, whole)
	}

	gitT(t, shallow, "commit", "-qam", "the checkout's own tip, clean")
	heldBox := func(got string) (bool, error) { return pinned[got], nil }
	once, _, err := SnapshotSafe(shallow, heldBox)
	if err != nil {
		t.Fatal(err)
	}
	gitT(t, shallow, "update-ref", "--", "refs/fabc/"+once, once) // the box holds and pins what the first send shipped
	pinned[once] = true
	again, _, err := SnapshotSafe(shallow, heldBox)
	if err != nil {
		t.Fatal(err)
	}
	if once != again {
		t.Fatalf("a retry of an unchanged shallow checkout shipped %q then %q: one key, two tips", once, again)
	}
	if !pinned[again] {
		t.Fatalf("the retry shipped %q, which the box does not hold: a new commit was made for one key", again)
	}
	headSHA := gitT(t, shallow, "rev-parse", "HEAD")
	pinned[headSHA] = true
	realTip, _, err := SnapshotSafe(shallow, heldBox)
	if err != nil {
		t.Fatal(err)
	}
	if realTip != headSHA {
		t.Fatalf("when both snapshot %q and real tip %q are held, SnapshotSafe shipped %q, want real tip %q", once, headSHA, realTip, headSHA)
	}

	for _, ref := range strings.Fields(gitT(t, shallow, "for-each-ref", "--format=%(refname)", "refs/fabc/")) {
		gitT(t, shallow, "update-ref", "-d", "--", ref)
	}
	unheld := map[string]bool{}
	for i := 0; i < 10; i++ {
		gitT(t, shallow, "commit", "-q", "--allow-empty", "-m", "filler "+strconv.Itoa(i))
		// gitT reads stdout, and `commit -q` writes none: HEAD is where the commit is.
		sha := gitT(t, shallow, "rev-parse", "HEAD")
		unheld[sha] = true
		gitT(t, shallow, "update-ref", "--", "refs/fabc/unheld"+strconv.Itoa(i), sha)
	}
	// HEAD goes past the ten, so heldOrSnapshot's own question about the tip is not one of the ten either.
	gitT(t, shallow, "commit", "-q", "--allow-empty", "-m", "HEAD, past the ten")
	questions := 0
	if _, _, err := SnapshotSafe(shallow, func(got string) (bool, error) {
		if unheld[got] {
			questions++
		}
		return false, nil
	}); err != nil {
		t.Fatal(err)
	}
	if questions != 8 {
		t.Fatalf("the walk asked fabd %d questions over 10 refs/fabc entries, want the newest 8", questions)
	}

	// A dirty checkout of one the caller may not write names the way on instead of git's own error.
	readonly()
	if err := os.WriteFile(filepath.Join(shallow, "untracked.txt"), []byte("x\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, _, err := Snapshot(shallow); err == nil || !strings.Contains(err.Error(), "this repository is read only here: name a commit, --ref SHA") {
		t.Fatalf("dirty and read only: %v", err)
	}
}
