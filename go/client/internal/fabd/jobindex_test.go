package fabd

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

func fileInode(t *testing.T, path string) uint64 {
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

func TestRecordJobRootSkipsNoOpRewriteAndCrossClientPingPong(t *testing.T) {
	// What the index file itself holds after a write: every write folds.
	defer func(d time.Duration) { jobroot.FoldEvery = d }(jobroot.FoldEvery)
	jobroot.FoldEvery = 0
	dir := t.TempDir()
	idxPath := filepath.Join(dir, "job-roots.json")
	root := filepath.Join(dir, "fabd-client")

	if err := recordJobRootAt(idxPath, "job_1", root, "proj-a", "repo-a"); err != nil {
		t.Fatalf("initial record: %v", err)
	}
	ino0 := fileInode(t, idxPath)

	// Identical repeat write for a recent entry must perform 0 disk writes (inode unchanged).
	if err := recordJobRootAt(idxPath, "job_1", root, "proj-a", "repo-a"); err != nil {
		t.Fatalf("repeat record: %v", err)
	}
	if got := fileInode(t, idxPath); got != ino0 {
		t.Fatalf("no-op record rewrote job-roots.json (inode %d -> %d)", ino0, got)
	}

	// Kept-client shape (only bound.FABD_PROJECT / bound.FABD_REPO, no top-level project/repo)
	// is semantically identical and must also skip rewriting.
	keptRaw := fmt.Sprintf(`{"job_kept": {"bound":{"FABD_PROJECT":"proj-a","FABD_REPO":"repo-a"},"root":%q}}`, root)
	if err := os.WriteFile(idxPath, []byte(keptRaw), 0o600); err != nil {
		t.Fatalf("seed kept shape: %v", err)
	}
	inoKept := fileInode(t, idxPath)
	if err := recordJobRootAt(idxPath, "job_kept", root, "proj-a", "repo-a"); err != nil {
		t.Fatalf("record matching kept shape: %v", err)
	}
	if got := fileInode(t, idxPath); got != inoKept {
		t.Fatalf("matching kept-client entry triggered rewrite (inode %d -> %d)", inoKept, got)
	}

	// A changed project or root must rewrite and persist the updated record.
	if err := recordJobRootAt(idxPath, "job_kept", root, "proj-b", "repo-b"); err != nil {
		t.Fatalf("record changed project: %v", err)
	}
	if got := fileInode(t, idxPath); got == inoKept {
		t.Fatalf("changed record failed to rewrite job-roots.json")
	}
	rec, ok, fresh := lookupJobRootFreshAt(idxPath, "job_kept")
	if !ok || !fresh || rec.Root != root || rec.Project != "proj-b" || rec.Repo != "repo-b" {
		t.Fatalf("lookup after update = (%+v, ok=%v, fresh=%v)", rec, ok, fresh)
	}
}

func TestRecordJobRootPromotesOldestHalfEntryAndEvictsPastMax(t *testing.T) {
	// What the index file itself holds after a write: every write folds.
	defer func(d time.Duration) { jobroot.FoldEvery = d }(jobroot.FoldEvery)
	jobroot.FoldEvery = 0
	dir := t.TempDir()
	idxPath := filepath.Join(dir, "job-roots.json")
	root := filepath.Join(dir, "fabd-client")

	// Seed jobIndexMax entries: job_0 (oldest) .. job_{jobIndexMax-1} (newest).
	var b strings.Builder
	b.WriteByte('{')
	for i := range jobIndexMax {
		if i > 0 {
			b.WriteString(", ")
		}
		fmt.Fprintf(&b, `"job_%d": {"root": %q, "project": "p", "repo": "r", "bound": {"FABD_PROJECT": "p", "FABD_REPO": "r"}}`, i, root)
	}
	b.WriteByte('}')
	if err := os.WriteFile(idxPath, []byte(b.String()), 0o600); err != nil {
		t.Fatalf("seed full index: %v", err)
	}
	inoFull := fileInode(t, idxPath)

	// Newest entry is fresh -> lookup reports fresh=true and re-recording skips rewrite.
	newest := fmt.Sprintf("job_%d", jobIndexMax-1)
	if _, ok, fresh := lookupJobRootFreshAt(idxPath, newest); !ok || !fresh {
		t.Fatalf("newest entry %s expected ok=true, fresh=true; got ok=%v fresh=%v", newest, ok, fresh)
	}
	if err := recordJobRootAt(idxPath, newest, root, "p", "r"); err != nil {
		t.Fatalf("record newest: %v", err)
	}
	if got := fileInode(t, idxPath); got != inoFull {
		t.Fatalf("re-recording newest entry rewrote full 4096-entry index (inode %d -> %d)", inoFull, got)
	}

	// Oldest entry (job_0) is in the oldest half -> lookup reports fresh=false and re-recording promotes it.
	if _, ok, fresh := lookupJobRootFreshAt(idxPath, "job_0"); !ok || fresh {
		t.Fatalf("oldest entry job_0 expected ok=true, fresh=false; got ok=%v fresh=%v", ok, fresh)
	}
	if err := recordJobRootAt(idxPath, "job_0", root, "p", "r"); err != nil {
		t.Fatalf("promote oldest: %v", err)
	}
	if got := fileInode(t, idxPath); got == inoFull {
		t.Fatalf("oldest-half entry was not promoted to prevent eviction")
	}
	if _, ok, fresh := lookupJobRootFreshAt(idxPath, "job_0"); !ok || !fresh {
		t.Fatalf("promoted job_0 expected ok=true, fresh=true; got ok=%v fresh=%v", ok, fresh)
	}

	// Adding a brand-new job evicts job_1 (now oldest) while keeping promoted job_0.
	if err := recordJobRootAt(idxPath, "job_brand_new", root, "p", "r"); err != nil {
		t.Fatalf("record brand new: %v", err)
	}
	if _, ok := lookupJobRootAt(idxPath, "job_1"); ok {
		t.Fatalf("job_1 should have been evicted past jobIndexMax")
	}
	if _, ok := lookupJobRootAt(idxPath, "job_0"); !ok {
		t.Fatalf("promoted job_0 should have been retained")
	}
	if _, ok := lookupJobRootAt(idxPath, "job_brand_new"); !ok {
		t.Fatalf("job_brand_new should be present")
	}
}
