package fabd

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// SnapshotSafe reads HEAD, its tree, the git dir and the shallow flag in one start; the snapshot it makes is the
// one Snapshot then ShallowSafe made.

// countingGit puts a git on PATH that logs each start and runs the real one; -> the log's path.
func countingGit(t *testing.T) string {
	t.Helper()
	real, err := exec.LookPath("git")
	if err != nil {
		t.Skip("no git")
	}
	dir := t.TempDir()
	logPath := filepath.Join(dir, "starts")
	script := "#!/bin/sh\necho \"$*\" >>" + logPath + "\nexec " + real + " \"$@\"\n"
	if err := os.WriteFile(filepath.Join(dir, "git"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	return logPath
}

func starts(t *testing.T, logPath string) []string {
	t.Helper()
	data, err := os.ReadFile(logPath)
	if err != nil {
		return nil
	}
	return strings.Split(strings.TrimSpace(string(data)), "\n")
}

func TestSnapshotSafeMakesTheSameSnapshotWithFewerGitStarts(t *testing.T) {
	full, shallow, _, _ := shallowPair(t)
	for _, tc := range []struct {
		name, repo string
		dirty      bool
		most       int
	}{
		{"clean", full, false, 2},      // rev-parse, status
		{"dirty", full, true, 8},
		{"shallow", shallow, true, 12}, // + for-each-ref and log (an earlier snapshot to stand on), log, commit-tree
	} {
		t.Run(tc.name, func(t *testing.T) {
			if tc.dirty {
				write(t, filepath.Join(tc.repo, "b.txt"), tc.name+" edit\n")
				write(t, filepath.Join(tc.repo, "new.txt"), "untracked\n")
			}
			wantTip, wantTree, err := Snapshot(tc.repo)
			if err != nil {
				t.Fatal(err)
			}
			if wantTip, err = ShallowSafe(tc.repo, wantTip, wantTree, nil); err != nil {
				t.Fatal(err)
			}
			logPath := countingGit(t)
			tip, tree, err := SnapshotSafe(tc.repo, nil)
			if err != nil {
				t.Fatal(err)
			}
			if tip != wantTip || tree != wantTree {
				t.Fatalf("SnapshotSafe = %s %s, Snapshot+ShallowSafe = %s %s", tip, tree, wantTip, wantTree)
			}
			if got := starts(t, logPath); len(got) == 0 || len(got) > tc.most {
				t.Fatalf("%d git starts (want 1..%d): %q", len(got), tc.most, got)
			}
		})
	}
}

func TestSnapshotSafeRefusesAnUnbornHead(t *testing.T) {
	repo := t.TempDir()
	runGit(t, repo, "init", "-q", repo)
	_, _, err := SnapshotSafe(repo, nil)
	if err == nil {
		t.Fatal("an unborn HEAD snapshot: expected an error")
	}
	if !strings.Contains(err.Error(), "this folder has no commit yet") {
		t.Fatalf("an unborn HEAD snapshot: %v", err)
	}
}
