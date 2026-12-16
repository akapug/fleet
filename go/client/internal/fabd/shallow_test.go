package fabd

import (
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

// 11-08: a private project's worktrees share a shallow clone. The compiled client (bin/fabc-client, which every release's bin/fabc
// hands `test` to) bundled the snapshot with its shallow parent, fabd's mirror unbundled commits whose parents it never
// held, and every ship to a node failed: 'Failed to traverse parents of commit'. client.py's shallow_safe cured only the
// Python path. Here a depth-1 clone's snapshot is bundled and unbundled into a fresh bare mirror, and the mirror can walk
// all it holds, as a push to a node must.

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
	safe, err := ShallowSafe(shallow, tip, tree)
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
	if again, _ := ShallowSafe(shallow, tip, tree); again != safe {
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
	safe, err := ShallowSafe(shallow, tip, tree)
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

func TestAFullCheckoutShipsItsTipUnchanged(t *testing.T) {
	full, _ := shallowPair(t)
	tip, tree, err := Snapshot(full)
	if err != nil {
		t.Fatal(err)
	}
	if safe, err := ShallowSafe(full, tip, tree); err != nil || safe != tip {
		t.Fatalf("%s %v, want %s", safe, err, tip)
	}
}

// 11-30: a checkout behind every one of fabd's newest tips asks about its own ancestors, nearest first, so a held one is
// its bundle's basis rather than shipping the whole history (client.py ancestors_of); a shallow one's list ends at its
// boundary.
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
