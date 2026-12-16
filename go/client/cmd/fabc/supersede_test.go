package main

import (
	"os/exec"
	"testing"
)

// supersedeKey spells fabd/client.py supersede_key's key byte for byte, so either client's run of one question supersedes
// the other's and no other question's (tests/fabd/test_supersede.py ClientKey pins the same two values).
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
