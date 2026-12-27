package fabsettings

import (
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

func TestWordsDeltaResolvesAgainstDefaultAndProjectLayer(t *testing.T) {
	dir := t.TempDir()
	tree := filepath.Join(dir, "tree")
	home := filepath.Join(dir, "fab")
	if err := os.MkdirAll(filepath.Join(tree, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(home, "demo"), 0o755); err != nil {
		t.Fatal(err)
	}
	catalog := `{"keys":{"dispatch.class_first":{"type":"words","scope":"project","default":["release-build","push-proof","keeper","new-default"],"empty_ok":true}}}`
	if err := os.WriteFile(filepath.Join(tree, "fleetd", "fab-defaults.json"), []byte(catalog), 0o644); err != nil {
		t.Fatal(err)
	}
	// Host delta drops one word and adds one word; new default word survives.
	if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(`{"dispatch.class_first":{"add":["custom"],"drop":["push-proof"]}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	// Project delta layers over the resolved host value.
	if err := os.WriteFile(filepath.Join(home, "demo", "settings.json"), []byte(`{"dispatch.class_first":{"add":["proj-only"],"drop":["keeper"]}}`), 0o644); err != nil {
		t.Fatal(err)
	}

	r := New(tree, home)
	gotHost, err := r.Setting("dispatch.class_first", "")
	if err != nil {
		t.Fatalf("host Setting: %v", err)
	}
	wantHost := []any{"release-build", "keeper", "new-default", "custom"}
	if !reflect.DeepEqual(gotHost, wantHost) {
		t.Fatalf("host delta = %#v, want %#v", gotHost, wantHost)
	}
	gotProj, err := r.Setting("dispatch.class_first", "demo")
	if err != nil {
		t.Fatalf("project Setting: %v", err)
	}
	wantProj := []any{"release-build", "new-default", "custom", "proj-only"}
	if !reflect.DeepEqual(gotProj, wantProj) {
		t.Fatalf("project delta = %#v, want %#v", gotProj, wantProj)
	}

	// Malformed delta (unknown key) is refused fail-closed.
	if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(`{"dispatch.class_first":{"add":["ok"],"extra":[]}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if _, err := New(tree, home).Setting("dispatch.class_first", ""); err == nil {
		t.Fatal("expected malformed delta object to be refused")
	}
}
