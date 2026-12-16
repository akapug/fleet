package fabd

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// 11-10: from the hub, a `fab test` of an agent's dirty checkout started git seven times before its first fabd call, each
// 10-25 ms on the loaded hub (staging/fabtrip_probe.py). SnapshotSafe reads HEAD, its tree, the git dir and the shallow
// flag in one start; the snapshot it makes is the one Snapshot then ShallowSafe made.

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
	full, shallow := shallowPair(t)
	for _, tc := range []struct {
		name, repo string
		dirty      bool
		most       int
	}{
		{"clean", full, false, 3},     // rev-parse, add, write-tree
		{"dirty", full, true, 5},      // + log, commit-tree
		{"shallow", shallow, true, 7}, // + log, commit-tree for the parentless commit
	} {
		t.Run(tc.name, func(t *testing.T) {
			if tc.dirty {
				write(t, filepath.Join(tc.repo, "f.txt"), tc.name+" edit\n")
				write(t, filepath.Join(tc.repo, "new.txt"), "untracked\n")
			}
			wantTip, wantTree, err := Snapshot(tc.repo)
			if err != nil {
				t.Fatal(err)
			}
			if wantTip, err = ShallowSafe(tc.repo, wantTip, wantTree); err != nil {
				t.Fatal(err)
			}
			logPath := countingGit(t)
			tip, tree, err := SnapshotSafe(tc.repo)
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
	if _, _, err := SnapshotSafe(repo); err == nil || !strings.Contains(err.Error(), "fab: git rev-parse failed") {
		t.Fatalf("an unborn HEAD snapshot: %v", err)
	}
}
