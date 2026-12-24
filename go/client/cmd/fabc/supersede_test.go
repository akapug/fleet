package main

import (
	"os/exec"
	"reflect"
	"strings"
	"testing"
)

func TestSupersedeKeyIsTheWholeQuestionSpelledAsThePythonClientSpellsIt(t *testing.T) {
	repo := makeGitRepo(t)
	if key := supersedeKey(repo, []string{"true"}, "", ""); key != "" {
		t.Fatalf("a key on a shared branch: %q", key)
	}
	if out, err := exec.Command("git", "-C", repo, "checkout", "-q", "-b", "lane/x").CombinedOutput(); err != nil {
		t.Fatalf("checkout: %v %s", err, out)
	}
	for _, c := range []struct{ ref, lane, want string }{
		{"", "", "lane/x|b5bea41b6c623f7c"},
		{"", "lane/x", "lane/x|b5bea41b6c623f7c"},
		{"HEAD", "mutant-1", "lane/x|89ace55ee86cc692"},
	} {
		if got := supersedeKey(repo, []string{"true"}, c.ref, c.lane); got != c.want {
			t.Fatalf("ref=%q lane=%q: %q, want %q", c.ref, c.lane, got, c.want)
		}
	}
	if supersedeKey(repo, nil, "", "") != "" {
		t.Fatal("a key with no question")
	}
}

// laneHead names the branch's own head and the remote's main before the local one; a shared or detached checkout says nothing.
func TestLaneHeadIsWhereTheLaneAndMainStand(t *testing.T) {
	repo := makeGitRepo(t)
	git := func(args ...string) string {
		out, err := exec.Command("git", append([]string{"-C", repo, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...).CombinedOutput()
		if err != nil {
			t.Fatalf("git %v: %v %s", args, err, out)
		}
		return strings.TrimSpace(string(out))
	}
	first := git("rev-parse", "HEAD")
	git("checkout", "-q", "-B", "main")
	if at := laneHead(repo, ""); at != nil {
		t.Fatalf("a shared branch said %v", at)
	}
	git("checkout", "-q", "-b", "lane/x")
	git("commit", "-q", "--allow-empty", "-m", "second")
	head := git("rev-parse", "HEAD")
	want := map[string]any{"lane": "lane/x", "head": head, "trunk": first}
	if at := laneHead(repo, ""); !reflect.DeepEqual(at, want) {
		t.Fatalf("%v, want %v", at, want)
	}
	// --ref names the lane, whatever branch the room has checked out.
	git("update-ref", "refs/heads/lane/y", first)
	git("update-ref", "refs/remotes/origin/lane/z", first)
	// A bare commit is the one branch's whose head it is, never the room's: none where none or several stand.
	only := git("commit-tree", "-p", head, "-m", "only", head+"^{tree}")
	both := git("commit-tree", "-p", head, "-m", "both", head+"^{tree}")
	none := git("commit-tree", "-p", head, "-m", "none", head+"^{tree}")
	for ref, sha := range map[string]string{"heads/lane/w": only, "remotes/origin/lane/w": only, "remotes/origin/lane/r": both, "heads/lane/s": both} {
		git("update-ref", "refs/"+ref, sha)
	}
	for ref, stands := range map[string][2]string{"lane/x": {"lane/x", head}, head: {"lane/x", head}, "lane/y": {"lane/y", first},
		"origin/lane/z": {"lane/z", first}, first: {}, "main": {}, only: {"lane/w", only}, both: {}, none: {}} {
		var wantAt map[string]any
		if stands[0] != "" {
			wantAt = map[string]any{"lane": stands[0], "head": stands[1], "trunk": first}
		}
		serves, err := servesWords(nil, repo, ref)
		lane, _ := serves["lane"].(string)
		if at := laneHead(repo, ref); err != nil || !reflect.DeepEqual(at, wantAt) || lane != stands[0] {
			t.Errorf("--ref %s: lane_head %v and serves.lane %q (%v), want %v and %q", ref, at, lane, err, wantAt, stands[0])
		}
	}
	git("update-ref", "refs/heads/lane/also", head)
	if at := laneHead(repo, head); at != nil {
		t.Fatalf("two branches at the room's own commit: %v", at)
	}
	git("update-ref", "-d", "refs/heads/lane/also")
	git("update-ref", "refs/remotes/origin/main", head)
	git("symbolic-ref", "refs/remotes/origin/HEAD", "refs/remotes/origin/lane/z")
	want["trunk"] = head
	if at := laneHead(repo, ""); !reflect.DeepEqual(at, want) {
		t.Fatalf("%v, want %v", at, want)
	}
	git("checkout", "-q", "--detach")
	if at := laneHead(repo, ""); at != nil {
		t.Fatalf("a detached checkout said %v", at)
	}
}
