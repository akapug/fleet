package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/jobroot"
)

func TestCurrentKeptJobRootHonorsSharedIndex(t *testing.T) {
	// What the index file itself holds after a write: every write folds.
	defer func(d time.Duration) { jobroot.FoldEvery = d }(jobroot.FoldEvery)
	jobroot.FoldEvery = 0
	home := t.TempDir()
	path := filepath.Join(home, "_global", ".state", "job-roots.json")
	if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
		t.Fatal(err)
	}
	var seed strings.Builder
	seed.WriteByte('{')
	for i := range 4095 {
		if i > 0 {
			seed.WriteByte(',')
		}
		fmt.Fprintf(&seed, `"job_%d":{"root":"/box","bound":{}}`, i)
	}
	seed.WriteByte('}')
	if err := os.WriteFile(path, []byte(seed.String()), 0600); err != nil {
		t.Fatal(err)
	}

	if err := os.Mkdir(path+".lock", 0700); err != nil {
		t.Fatal(err)
	}
	_ = jobroot.Write(path, "job_new", "/box", nil)
	data, err := os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	if string(data) != seed.String() {
		t.Error("kept writer replaced the index without acquiring the shared lock")
	}
	if err := os.Remove(path + ".lock"); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(path, []byte(seed.String()), 0600); err != nil {
		t.Fatal(err)
	}

	_ = jobroot.Write(path, "job_new", "/box", nil)
	data, err = os.ReadFile(path)
	if err != nil {
		t.Fatal(err)
	}
	var index map[string]json.RawMessage
	if err := json.Unmarshal(data, &index); err != nil {
		t.Fatal(err)
	}
	if len(index) != 4096 || index["job_0"] == nil || index["job_new"] == nil {
		t.Fatalf("kept writer left %d rows (first present %v, new present %v), want 4096 with both", len(index), index["job_0"] != nil, index["job_new"] != nil)
	}
}
