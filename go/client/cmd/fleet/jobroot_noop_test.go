package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/jobroot"
)

func jobRootInode(t *testing.T, path string) uint64 {
	t.Helper()
	info, err := os.Stat(path)
	if err != nil {
		t.Fatalf("stat %s: %v", path, err)
	}
	st, ok := info.Sys().(*syscall.Stat_t)
	if !ok {
		t.Fatalf("stat %s: unexpected sys type %T", path, info.Sys())
	}
	return st.Ino
}

func TestJobRootSkipsNoOpRewriteAndPromotesOldestHalf(t *testing.T) {
	// What the index file itself holds after a write: every write folds.
	defer func(d time.Duration) { jobroot.FoldEvery = d }(jobroot.FoldEvery)
	jobroot.FoldEvery = 0
	home := t.TempDir()
	path := filepath.Join(home, "_global", ".state", "job-roots.json")
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}

	// Entry written in fabclient's shape (top-level project/repo + bound) matches kept-client bound semantically.
	seed := `{"job_a": {"root": "/box", "project": "p1", "repo": "r1", "bound": {"FABD_PROJECT": "p1", "FABD_REPO": "r1"}}}`
	if err := os.WriteFile(path, []byte(seed), 0o600); err != nil {
		t.Fatal(err)
	}
	ino0 := jobRootInode(t, path)
	_ = jobroot.Write(path, "job_a", "/box", map[string]string{"FABD_PROJECT": "p1", "FABD_REPO": "r1"})
	if got := jobRootInode(t, path); got != ino0 {
		t.Fatalf("matching recent job rewrote job-roots.json (inode %d -> %d)", ino0, got)
	}

	// Changed binding must still rewrite.
	_ = jobroot.Write(path, "job_a", "/box", map[string]string{"FABD_PROJECT": "p2", "FABD_REPO": "r2"})
	if got := jobRootInode(t, path); got == ino0 {
		t.Fatalf("changed binding failed to rewrite job-roots.json")
	}

	// Full jobroot.Max index: newest entry skips rewrite, oldest-half entry promotes to newest.
	var b strings.Builder
	b.WriteByte('{')
	for i := range jobroot.Max {
		if i > 0 {
			b.WriteString(", ")
		}
		fmt.Fprintf(&b, `"job_%d": {"root": "/box", "bound": {}}`, i)
	}
	b.WriteByte('}')
	if err := os.WriteFile(path, []byte(b.String()), 0o600); err != nil {
		t.Fatal(err)
	}
	inoFull := jobRootInode(t, path)
	newest := fmt.Sprintf("job_%d", jobroot.Max-1)
	_ = jobroot.Write(path, newest, "/box", nil)
	if got := jobRootInode(t, path); got != inoFull {
		t.Fatalf("newest entry rewrote full index (inode %d -> %d)", inoFull, got)
	}
	_ = jobroot.Write(path, "job_0", "/box", nil)
	if got := jobRootInode(t, path); got == inoFull {
		t.Fatalf("oldest-half entry job_0 was not promoted")
	}
	entries := jobroot.Read(path)
	if len(entries) != jobroot.Max || entries[len(entries)-1].Key != "job_0" {
		t.Fatalf("after promote: len=%d last=%q, want len=%d last=job_0", len(entries), entries[len(entries)-1].Key, jobroot.Max)
	}
}
