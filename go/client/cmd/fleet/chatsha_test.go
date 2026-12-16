package main

import (
	"os"
	"os/exec"
	"strings"
	"testing"
)

// The padded-sha check runs here, in the caller's checkout, and fleetd runs no git for it (task/12265 follow-on).
func TestTheCheckoutMeasuresTheShasACallSends(t *testing.T) {
	tree := t.TempDir()
	git := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-C", tree}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_AUTHOR_NAME=a", "GIT_AUTHOR_EMAIL=a@b", "GIT_COMMITTER_NAME=a", "GIT_COMMITTER_EMAIL=a@b")
		out, err := cmd.Output()
		if err != nil {
			t.Fatalf("git %v: %v", args, err)
		}
		return strings.TrimSpace(string(out))
	}
	git("init", "-q")
	git("commit", "-q", "--allow-empty", "-m", "x")
	head := git("rev-parse", "HEAD")
	pad := "0"
	if head[12] == '0' {
		pad = "1"
	}
	padded := head[:12] + strings.Repeat(pad, 28)
	if got := chatShaFindingsIn(tree, "no", "token", "here", head[:8]); got != nil {
		t.Fatalf("no 40-hex: %v", got)
	}
	if got := chatShaFindingsIn(tree, "tip", head); len(got) != 0 {
		t.Fatalf("a real sha: %v", got)
	}
	got := chatShaFindingsIn(tree, "tip "+padded)
	if len(got) != 1 || got[0]["token"] != padded || got[0]["prefix"] != head[:12] || got[0]["real"] != head {
		t.Fatalf("a padded sha: %v", got)
	}
	if got := chatShaFindingsIn(t.TempDir(), padded); got != nil {
		t.Fatalf("outside a checkout nothing is measured: %v", got)
	}
}
