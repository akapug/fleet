package fabd

import (
	"errors"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

// The compiled client (bin/fabc-client, which every release's bin/fabc hands `test` to) bundled the snapshot with
// its shallow parent, fabd's mirror unbundled commits whose parents it never held, and every ship to a node
// failed: 'Failed to traverse parents of commit'. client.py's shallow_safe cured only the Python path. Here a
// depth-1 clone's snapshot is bundled and unbundled into a fresh bare mirror, and the mirror can walk all it
// holds, as a push to a node must.

func shallowPair(t *testing.T) (full, shallow string) {
	t.Helper()
	tmp := t.TempDir()
	full = filepath.Join(tmp, "full")
	runGit(t, tmp, "init", "-q", full)
	runGit(t, full, "config", "user.name", "t")
	runGit(t, full, "config", "user.email", "t@example.invalid")
	for n := 0; n < 3; n++ {
		write(t, filepath.Join(full, "f.txt"), strconv.Itoa(n)+"\n")
		runGit(t, full, "add", "f.txt")
		runGit(t, full, "commit", "-qm", "c"+strconv.Itoa(n))
	}
	shallow = filepath.Join(tmp, "shallow")
	runGit(t, tmp, "clone", "-q", "--depth", "1", "file://"+full, shallow)
	return full, shallow
}

// mirrorWalks bundles tip as ShipSource does, unbundles it into a fresh bare mirror, and walks the mirror.
func mirrorWalks(t *testing.T, repo, tip string) bool {
	t.Helper()
	tmp := t.TempDir()
	runGit(t, repo, "update-ref", "refs/fabc/t", tip)
	bundle := filepath.Join(tmp, "s.bundle")
	runGit(t, repo, "bundle", "create", "--quiet", bundle, "refs/fabc/t")
	mirror := filepath.Join(tmp, "mirror.git")
	runGit(t, tmp, "init", "-q", "--bare", mirror)
	runGit(t, mirror, "bundle", "unbundle", bundle)
	return exec.Command("git", "-C", mirror, "rev-list", "--objects", tip).Run() == nil
}

func TestAShallowCheckoutsTipShipsAsOneParentlessCommitOfItsTree(t *testing.T) {
	_, shallow := shallowPair(t)
	head := runGit(t, shallow, "rev-parse", "HEAD")
	tip, tree, err := Snapshot(shallow)
	if err != nil || tip != head {
		t.Fatalf("a clean checkout's snapshot is HEAD: %s %v", tip, err)
	}
	if mirrorWalks(t, shallow, tip) {
		t.Fatal("the cure is moot: a shallow HEAD's bundle walks in a mirror")
	}
	safe, err := ShallowSafe(shallow, tip, tree, nil)
	if err != nil {
		t.Fatal(err)
	}
	if got := runGit(t, shallow, "rev-parse", safe+"^{tree}"); got != tree {
		t.Fatalf("tree %s, want %s", got, tree)
	}
	if got := runGit(t, shallow, "rev-list", "--parents", "-n", "1", safe); got != safe {
		t.Fatalf("not parentless: %s", got)
	}
	if !strings.Contains(runGit(t, shallow, "log", "-1", "--format=%s", safe), "from a shallow checkout") {
		t.Fatal("subject does not say where it came from")
	}
	if !mirrorWalks(t, shallow, safe) {
		t.Fatal("the mirror cannot walk the parentless commit")
	}
	if again, _ := ShallowSafe(shallow, tip, tree, nil); again != safe {
		t.Fatalf("the same tip is the same commit: %s then %s", safe, again)
	}
}

func TestADirtyShallowCheckoutShipsItsWorkingTree(t *testing.T) {
	_, shallow := shallowPair(t)
	write(t, filepath.Join(shallow, "f.txt"), "dirty\n")
	tip, tree, err := Snapshot(shallow)
	if err != nil {
		t.Fatal(err)
	}
	safe, err := ShallowSafe(shallow, tip, tree, nil)
	if err != nil {
		t.Fatal(err)
	}
	if got := runGit(t, shallow, "show", safe+":f.txt"); got != "dirty" {
		t.Fatalf("f.txt %q", got)
	}
	if !mirrorWalks(t, shallow, safe) {
		t.Fatal("the mirror cannot walk the dirty snapshot")
	}
}

func TestAShallowCheckoutsTipFabdHoldsShipsAsItself(t *testing.T) {
	_, shallow := shallowPair(t)
	head := runGit(t, shallow, "rev-parse", "HEAD")
	tree := runGit(t, shallow, "rev-parse", "HEAD^{tree}")
	snapshot, err := ShallowSafe(shallow, head, tree, nil)
	if err != nil || snapshot == head {
		t.Fatalf("the shallow snapshot is a commit of its own: %s %v", snapshot, err)
	}
	var asked []string
	held := func(answer bool, fail error) func(string) (bool, error) {
		return func(tip string) (bool, error) { asked = append(asked, tip); return answer, fail }
	}
	if got, err := ShallowSafe(shallow, head, tree, held(true, nil)); err != nil || got != head {
		t.Fatalf("a held tip ships as itself: %s %v, want %s", got, err, head)
	}
	if got, _, err := SnapshotSafe(shallow, held(true, nil)); err != nil || got != head {
		t.Fatalf("a clean shallow HEAD fabd holds ships as itself: %s %v, want %s", got, err, head)
	}
	if got, _ := ShallowSafe(shallow, head, tree, held(false, nil)); got != snapshot {
		t.Fatalf("a tip fabd does not hold is the snapshot: %s, want %s", got, snapshot)
	}
	if got, _ := ShallowSafe(shallow, head, tree, held(true, errors.New("no answer"))); got != snapshot {
		t.Fatalf("an unanswered question is the snapshot: %s, want %s", got, snapshot)
	}
	if want := []string{head, head, head, head}; strings.Join(asked, ",") != strings.Join(want, ",") {
		t.Fatalf("asked %v, want the tip each time", asked)
	}
	write(t, filepath.Join(shallow, "f.txt"), "dirty\n")
	asked = nil
	if got, _, err := SnapshotSafe(shallow, held(true, nil)); err != nil || got == head || len(asked) != 0 {
		t.Fatalf("a dirty snapshot is never a held tip: %s %v asked %v", got, err, asked)
	}
	full, _ := shallowPair(t)
	asked = nil
	if _, err := ShallowSafe(full, runGit(t, full, "rev-parse", "HEAD"), tree, held(false, nil)); err != nil || len(asked) != 0 {
		t.Fatalf("a full checkout asks fabd nothing: %v %v", err, asked)
	}
}

func TestAFullCheckoutShipsItsTipUnchanged(t *testing.T) {
	full, _ := shallowPair(t)
	tip, tree, err := Snapshot(full)
	if err != nil {
		t.Fatal(err)
	}
	if safe, err := ShallowSafe(full, tip, tree, nil); err != nil || safe != tip {
		t.Fatalf("%s %v, want %s", safe, err, tip)
	}
}

func TestAncestorsOfStepsBackByPowersOfTwo(t *testing.T) {
	full, shallow := shallowPair(t)
	for n := 3; n < 6; n++ {
		write(t, filepath.Join(full, "f.txt"), strconv.Itoa(n)+"\n")
		runGit(t, full, "commit", "-qam", "c"+strconv.Itoa(n))
	}
	bases, err := AncestorsOf(full, "HEAD", 16)
	if err != nil {
		t.Fatal(err)
	}
	var want []string
	for _, back := range []string{"HEAD~1", "HEAD~2", "HEAD~4"} {
		want = append(want, runGit(t, full, "rev-parse", back))
	}
	if strings.Join(bases, " ") != strings.Join(want, " ") {
		t.Fatalf("bases %v, want %v", bases, want)
	}
	if none, err := AncestorsOf(shallow, "HEAD", 16); err != nil || len(none) != 0 {
		t.Fatalf("a depth-1 clone has no ancestor to ask: %v %v", none, err)
	}
}
