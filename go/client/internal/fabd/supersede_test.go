package fabd

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// gitStandIn returns a PATH entry whose git logs every invocation to logPath and then passes on to the
// real git. It records each call's args so the test can count how many times git symbolic-ref was started.
func gitStandIn(t *testing.T, logPath string) string {
	t.Helper()
	dir := t.TempDir()
	// Find the real git before we put our stand-in on PATH.
	realGit, err := exec.LookPath("git")
	if err != nil {
		t.Fatal(err)
	}
	script := "#!/bin/sh\n" +
		"printf '%s ' \"$@\" >> " + logPath + "\n" +
		"printf '\\n' >> " + logPath + "\n" +
		"exec " + realGit + " \"$@\"\n"
	standIn := filepath.Join(dir, "git")
	if err := os.WriteFile(standIn, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	return dir
}

func TestSupersedeBranchReadsOncePerFolder(t *testing.T) {
	ResetBranchCache()

	base := t.TempDir()
	repoA := filepath.Join(base, "repoA")
	repoB := filepath.Join(base, "repoB")

	// Set up repoA with a branch.
	if err := os.MkdirAll(repoA, 0o755); err != nil {
		t.Fatal(err)
	}
	git := func(dir string, args ...string) {
		cmd := exec.Command("git", append([]string{"-C", dir, "-c", "user.name=t", "-c", "user.email=t@example.invalid"}, args...)...)
		cmd.Env = append(os.Environ(), "GIT_CONFIG_GLOBAL=/dev/null", "GIT_CONFIG_NOSYSTEM=1")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("git %v: %v: %s", args, err, out)
		}
	}
	git(repoA, "init", "-q", "-b", "lane/a")
	git(repoA, "commit", "-q", "--allow-empty", "-m", "first")

	// Set up repoB with a different branch.
	if err := os.MkdirAll(repoB, 0o755); err != nil {
		t.Fatal(err)
	}
	git(repoB, "init", "-q", "-b", "lane/b")
	git(repoB, "commit", "-q", "--allow-empty", "-m", "first")

	logPath := filepath.Join(base, "git.log")
	standIn := gitStandIn(t, logPath)

	// Put the stand-in on PATH.
	t.Setenv("PATH", standIn+":"+os.Getenv("PATH"))

	// One submit's three askers for repoA.
	question := []string{"test", "cmd"}
	ref := ""
	supersedeKey := SupersedeKey(repoA, question, ref, "", "")
	laneHead := LaneHead(repoA, ref)
	serves, err := ServesWords(nil, repoA, ref)
	if err != nil {
		t.Fatalf("ServesWords: %v", err)
	}

	// Count git symbolic-ref calls for repoA.
	logData, err := os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("read log: %v", err)
	}
	countA := 0
	for _, line := range strings.Split(string(logData), "\n") {
		if strings.Contains(line, "symbolic-ref") && strings.Contains(line, repoA) {
			countA++
		}
	}
	if countA != 1 {
		t.Fatalf("repoA: git symbolic-ref started %d times, want 1 (log:\n%s)", countA, logData)
	}

	// Check the results are correct.
	if supersedeKey == "" {
		t.Fatal("SupersedeKey returned empty")
	}
	if laneHead == nil {
		t.Fatal("LaneHead returned nil")
	}
	if lane, _ := serves["lane"].(string); lane != "lane/a" {
		t.Fatalf("ServesWords lane = %q, want lane/a", lane)
	}

	// Second case: switch repoB to a different branch, then ask again.
	ResetBranchCache()
	git(repoB, "checkout", "-q", "-b", "lane/b2")
	git(repoB, "commit", "-q", "--allow-empty", "-m", "second")

	// Clear the log and ask again for repoB.
	if err := os.WriteFile(logPath, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	supersedeKeyB := SupersedeKey(repoB, question, ref, "", "")
	laneHeadB := LaneHead(repoB, ref)
	servesB, err := ServesWords(nil, repoB, ref)
	if err != nil {
		t.Fatalf("ServesWords repoB: %v", err)
	}

	logData, err = os.ReadFile(logPath)
	if err != nil {
		t.Fatalf("read log: %v", err)
	}
	countB := 0
	for _, line := range strings.Split(string(logData), "\n") {
		if strings.Contains(line, "symbolic-ref") && strings.Contains(line, repoB) {
			countB++
		}
	}
	if countB != 1 {
		t.Fatalf("repoB: git symbolic-ref started %d times, want 1 (log:\n%s)", countB, logData)
	}

	if supersedeKeyB == "" {
		t.Fatal("SupersedeKey repoB returned empty")
	}
	if laneHeadB == nil {
		t.Fatal("LaneHead repoB returned nil")
	}
	if lane, _ := servesB["lane"].(string); lane != "lane/b2" {
		t.Fatalf("ServesWords repoB lane = %q, want lane/b2", lane)
	}
}
