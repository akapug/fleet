package main

import (
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// TestUnknownVerbWritesNoObjectAndNeverRunsAnotherFab: a verb this client does not serve is refused before anything is
// written to the caller's repo, and no other `fab` on PATH is named or run: there is no older release. The PATH `fab`
// here is a stub; it must not run.
func TestUnknownVerbWritesNoObjectAndNeverRunsAnotherFab(t *testing.T) {
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FAB_HOME", t.TempDir())
	repo := makeGitRepo(t)
	if err := os.WriteFile(filepath.Join(repo, "dirty.txt"), []byte("y\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	bin := t.TempDir()
	ran := filepath.Join(t.TempDir(), "ran")
	if err := os.WriteFile(filepath.Join(bin, "fab"), []byte("#!/bin/sh\ntouch "+ran+"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	wd, _ := os.Getwd()
	if err := os.Chdir(repo); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.Chdir(wd) })
	objects := func() int {
		n := 0
		filepath.Walk(filepath.Join(repo, ".git", "objects"), func(_ string, info os.FileInfo, err error) error {
			if err == nil && info.Mode().IsRegular() {
				n++
			}
			return nil
		})
		return n
	}
	if objects() == 0 {
		t.Fatal("the repo has no objects to count: the guard would see nothing")
	}
	for _, argv := range [][]string{{"zzz"}, {"zzz", "list"}, {"zzz", "--repo", repo, "list"}} {
		before := objects()
		stderr, code := captureStderr(t, argv)
		if code == 0 || objects() != before {
			t.Fatalf("%v: exit %d, objects %d -> %d; want a refusal that writes nothing", argv, code, before, objects())
		}
		if strings.Contains(stderr, filepath.Join(bin, "fab")) {
			t.Fatalf("%v: the refusal names another fab on PATH:\n%s", argv, stderr)
		}
	}
	if _, err := os.Stat(ran); err == nil {
		t.Fatal("a refusal ran the other fab")
	}
}

func captureStderr(t *testing.T, argv []string) (string, int) {
	t.Helper()
	old := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	done := make(chan []byte)
	go func() { buf, _ := io.ReadAll(r); done <- buf }()
	code := run(argv)
	w.Close()
	os.Stderr = old
	return string(<-done), code
}
