package fabd

import (
	"fmt"
	"os"
	"path/filepath"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/jobroot"
)

func TestJobRootsAreAppendedBetweenFolds(t *testing.T) {
	path := filepath.Join(t.TempDir(), "job-roots.json")
	if err := recordJobRootAt(path, "job_first", "/box", "p", "r"); err != nil {
		t.Fatal(err)
	}
	whole, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var wg sync.WaitGroup
	for n := range 40 {
		wg.Add(2)
		go func() {
			defer wg.Done()
			if err := recordJobRootAt(path, fmt.Sprintf("job_a%d", n), "/box", "p", "r"); err != nil {
				t.Error(err)
			}
		}()
		go func() {
			defer wg.Done()
			if err := jobroot.Write(path, fmt.Sprintf("job_b%d", n), "/box", nil); err != nil {
				t.Error(err)
			}
		}()
	}
	wg.Wait()
	if now, _ := os.ReadFile(path); string(now) != string(whole) {
		t.Fatalf("the index was rewritten for a new job: %d bytes, was %d", len(now), len(whole))
	}
	held := func(job string) {
		t.Helper()
		if _, ok := lookupJobRootAt(path, job); !ok {
			t.Fatalf("%s is not held", job)
		}
	}
	for n := range 40 {
		held(fmt.Sprintf("job_a%d", n))
		held(fmt.Sprintf("job_b%d", n))
	}
	if got := len(jobroot.Read(path)); got != 81 {
		t.Fatalf("%d records, want 81", got)
	}

	// A cut in the middle of a line loses that line alone.
	f, err := os.OpenFile(path+".add", os.O_APPEND|os.O_WRONLY, 0o600)
	if err != nil {
		t.Fatal(err)
	}
	if _, err := f.WriteString(`{"job":"job_cut","rec":{"ro`); err != nil {
		t.Fatal(err)
	}
	f.Close()
	if err := recordJobRootAt(path, "job_after", "/box", "p", "r"); err != nil {
		t.Fatal(err)
	}
	held("job_first")
	held("job_a0")
	held("job_after")
	if _, ok := lookupJobRootAt(path, "job_cut"); ok {
		t.Fatal("a half line was read as a record")
	}

	// The fold puts every record in the index and takes the appended file away.
	jobroot.FoldEvery = 0
	defer func() { jobroot.FoldEvery = 60e9 }()
	if err := recordJobRootAt(path, "job_fold", "/box", "p", "r"); err != nil {
		t.Fatal(err)
	}
	if _, err := os.Stat(path + ".add"); !os.IsNotExist(err) {
		t.Fatalf("the appended file stayed after a fold: %v", err)
	}
	held("job_after")
	held("job_b39")
	if got := len(jobroot.Read(path)); got != 83 {
		t.Fatalf("%d records after the fold, want 83", got)
	}
}
