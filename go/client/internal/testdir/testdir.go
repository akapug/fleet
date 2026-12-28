// Package testdir lays the four files a client test reads that stand outside go/client: the two route tables and
// the two settings catalogs. A test read them by relative path (../../../routes.json and so on) because a release
// keeps them beside the client it ships; a checkout does not, and a tracked link for them empties the warm test
// folder on every box and lets product-names find 67 names through it. So a test that needs one asks for a folder
// that has it, and reads it from there.
package testdir

import (
	"os"
	"path/filepath"
	"runtime"
	"testing"
)

// files are the four, from where this repository keeps them to the folder a test reads them from. The route tables
// stand in go/kept-client; the catalogs are the shipped ones the client is built against, under their release names.
var files = [][2]string{
	{"go/kept-client/routes.json", "routes.json"},
	{"go/kept-client/routes-client.json", "routes-client.json"},
	{"rust/crates/fleetd-store/src/settings/shipped_fleet.json", "fleetd/defaults.json"},
	{"rust/crates/fleetd-store/src/settings/shipped_fab.json", "fleetd/fab-defaults.json"},
}

// Dir returns a folder holding the four, laid as a release lays them, and its path. The folder is the test's own and
// goes with the test. A test that reads none of the four never calls it and pays nothing.
func Dir(t *testing.T) string {
	t.Helper()
	_, file, _, ok := runtime.Caller(0)
	if !ok {
		t.Fatal("runtime.Caller failed")
	}
	// go/client/internal/testdir/testdir.go -> the repository root is four levels up.
	root := filepath.Clean(filepath.Join(filepath.Dir(file), "..", "..", "..", ".."))
	dir := t.TempDir()
	for _, pair := range files {
		raw, err := os.ReadFile(filepath.Join(root, pair[0]))
		if err != nil {
			t.Fatalf("read %s: %v", pair[0], err)
		}
		at := filepath.Join(dir, pair[1])
		if err := os.MkdirAll(filepath.Dir(at), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(at, raw, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	return dir
}
