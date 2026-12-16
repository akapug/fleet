package main

import (
	"os"
	"os/exec"
	"strings"
	"testing"
)

// staleRepo is main at one commit and lane/x holding A then B, both citing task/777, checked out on main.
func staleRepo(t *testing.T) (string, func(...string) string, string, string) {
	tree := t.TempDir()
	git := func(args ...string) string {
		cmd := exec.Command("git", append([]string{"-C", tree}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1", "GIT_AUTHOR_NAME=a", "GIT_AUTHOR_EMAIL=a@b",
			"GIT_COMMITTER_NAME=a", "GIT_COMMITTER_EMAIL=a@b")
		out, err := cmd.Output()
		if err != nil {
			t.Fatalf("git %v: %v", args, err)
		}
		return strings.TrimSpace(string(out))
	}
	git("init", "-q", "-b", "main")
	for _, c := range [][2]string{{"base", "base"}, {"a", "fix(777): the cure"}, {"b", "fix(777): the cure, take two"}} {
		if c[0] == "a" {
			git("checkout", "-q", "-b", "lane/x")
		}
		if err := os.WriteFile(tree+"/"+c[0], []byte(c[0]), 0o644); err != nil {
			t.Fatal(err)
		}
		git("add", c[0])
		git("commit", "-qm", c[1])
	}
	a, b := git("rev-parse", "HEAD~1"), git("rev-parse", "HEAD")
	git("checkout", "-q", "main")
	return tree, git, a, b
}

func newest(got map[string]any) string {
	newer, _ := got["newer"].([]map[string]any)
	if len(newer) == 0 {
		return ""
	}
	return newer[0]["sha"].(string)
}

// One project, 11-26 (row f22a3d740f1a): a review of tip A while lane/x holds A..B names B; a review of B, the newest, names none.
func TestATipItsLaneMovedPastNamesTheNewerCommit(t *testing.T) {
	tree, _, a, b := staleRepo(t)
	got := chatStaleIn(tree, a)
	if got["state"] != "stale" || got["landed"] != false || got["count"] != 1 || newest(got) != b || got["trunk"] != "main" {
		t.Fatalf("A while lane/x holds A..B: %v", got)
	}
	if ref := got["newer"].([]map[string]any)[0]["ref"]; ref != "lane/x" {
		t.Fatalf("the newer commit's lane: %v", ref)
	}
	if got := chatStaleIn(tree, b); got["state"] != "current" || got["count"] != 0 {
		t.Fatalf("B is the newest: %v", got)
	}
}

// The 11-26 shape exactly: both landed on the trunk. A reads landed and stale on its task, B landed and current, and a later commit
// of another task, or a merge that carries the tip in, is never counted.
func TestALandedTipStillNamesItsTasksLaterCommit(t *testing.T) {
	tree, git, a, b := staleRepo(t)
	git("merge", "-q", "--no-ff", "-m", "batch 1: task/777 the cure (AGREED)", "lane/x")
	if err := os.WriteFile(tree+"/c", []byte("c"), 0o644); err != nil {
		t.Fatal(err)
	}
	git("add", "c")
	git("commit", "-qm", "feat(888): something else")
	got := chatStaleIn(tree, a)
	if got["state"] != "stale" || got["landed"] != true || got["count"] != 1 || newest(got) != b {
		t.Fatalf("landed A: %v", got)
	}
	if tasks := got["tasks"].([]string); len(tasks) != 1 || tasks[0] != "777" {
		t.Fatalf("tasks: %v", tasks)
	}
	if got := chatStaleIn(tree, b); got["state"] != "current" || got["landed"] != true {
		t.Fatalf("landed B: %v", got)
	}
}

func TestATipThisCheckoutCannotReadIsUnknown(t *testing.T) {
	_, _, a, _ := staleRepo(t)
	if got := chatStaleIn(t.TempDir(), a); got["state"] != "UNKNOWN" {
		t.Fatalf("no checkout: %v", got)
	}
	other, _, _, _ := staleRepo(t)
	if got := chatStaleIn(other, strings.Repeat("e", 40)); got["state"] != "UNKNOWN" || !strings.Contains(got["why"].(string), "does not hold") {
		t.Fatalf("a checkout without the tip: %v", got)
	}
}

func TestOnlyAReviewCallNamesATip(t *testing.T) {
	tip := strings.Repeat("a", 40)
	for _, c := range []struct {
		words []string
		want  string
	}{
		{[]string{"invite", "seat-b", "read", "this", "--tip", tip, "--no-converge"}, tip},
		{[]string{"agree", "room", tip, "--author", "--bar", "b", "--falsifiers", "x", "--findings", "none"}, tip},
		{[]string{"agree", "--bar", tip, "room", tip}, tip},
		{[]string{"agree", "room", "design"}, ""},
		{[]string{"say", "room", "--marker", "YIELD", tip}, ""},
		{[]string{"invite", "seat-b", "topic", tip}, ""},
	} {
		if got := chatStaleTip(c.words); got != c.want {
			t.Errorf("%v: %q, want %q", c.words, got, c.want)
		}
	}
	if got := chatStaleTaskIDs("fix(12953): bind READY\n\nsee task/12900 too"); strings.Join(got, ",") != "12900,12953" {
		t.Errorf("task ids: %v", got)
	}
	if got := chatStaleTaskIDs("fix(meld): no number\n\nrow 22c1e916e4e1"); len(got) != 0 {
		t.Errorf("no task ids: %v", got)
	}
}
