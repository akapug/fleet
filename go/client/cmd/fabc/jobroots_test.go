package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/fabd"
	"github.com/akapug/fleet/client/internal/jobroot"
)

func TestRememberJobRootRecordsTheSubmitsBinding(t *testing.T) {
	// What the index file itself holds after a write: every write folds.
	defer func(d time.Duration) { jobroot.FoldEvery = d }(jobroot.FoldEvery)
	jobroot.FoldEvery = 0
	home := t.TempDir()
	t.Setenv("FAB_HOME", home)
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_PROJECT", "proj-250")
	path := filepath.Join(home, "_global", ".state", "job-roots.json")
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	old := `{"job_a": {"root": "/r/a", "bound": {}}, "job_b": {"root": "/r/b", "bound": {}}}`
	if err := os.WriteFile(path, []byte(old), 0o600); err != nil {
		t.Fatal(err)
	}
	rememberJobRoot("job_a", "/box", &fabd.Binding{Project: "proj-250", Repo: "proj-250"})
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	want := `{"job_b": {"root": "/r/b", "bound": {}}, "job_a": {"bound":{"FABD_PROJECT":"proj-250","FABD_REPO":"proj-250"},"root":"/box"}}`
	if string(data) != want {
		t.Fatalf("cache:\n%s\nwant:\n%s", data, want)
	}
	var doc map[string]map[string]any
	if err := json.Unmarshal(data, &doc); err != nil {
		t.Fatal(err)
	}
}

// TestRememberJobRootUnboundAndCapped: a submit with no project binding records an empty binding, and the cache keeps
// only the newest jobroot.Max jobs.
func TestRememberJobRootUnboundAndCapped(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FAB_HOME", home)
	t.Setenv("FABD_PROJECT", "")
	t.Setenv("FABD_CLIENT_ROOT", "/own")
	path := filepath.Join(home, "_global", ".state", "job-roots.json")
	if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
		t.Fatal(err)
	}
	var b strings.Builder
	b.WriteString("{")
	for i := 0; i < jobroot.Max; i++ {
		if i > 0 {
			b.WriteString(", ")
		}
		fmt.Fprintf(&b, `"job_%d": {"root": "/r", "bound": {}}`, i)
	}
	b.WriteString("}")
	if err := os.WriteFile(path, []byte(b.String()), 0o600); err != nil {
		t.Fatal(err)
	}
	rememberJobRoot("job_new", "", &fabd.Binding{Project: "own", Repo: "own"})
	entries := jobroot.Read(path)
	if len(entries) != jobroot.Max || entries[0].Key != "job_1" || entries[len(entries)-1].Key != "job_new" {
		t.Fatalf("cap or order wrong: %d entries, first %q last %q", len(entries), entries[0].Key, entries[len(entries)-1].Key)
	}
	var last map[string]any
	if err := json.Unmarshal(entries[len(entries)-1].Value, &last); err != nil {
		t.Fatal(err)
	}
	if last["root"] != "/own" || len(last["bound"].(map[string]any)) != 0 {
		t.Fatalf("unbound entry: %v", last)
	}
}

// TestRememberJobRootNeverFails: an unwritable state directory leaves the submit alone.
func TestRememberJobRootNeverFails(t *testing.T) {
	home := t.TempDir()
	if err := os.WriteFile(filepath.Join(home, "_global"), []byte("a file, not a directory"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAB_HOME", home)
	rememberJobRoot("job_x", "/box", &fabd.Binding{Project: "p", Repo: "p"})
}
