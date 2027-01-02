package fabd

import (
	"os"
	"path/filepath"
	"reflect"
	"testing"
)

func TestTestByNameWordsReadsTheProjectsOwnSaying(t *testing.T) {
	home := t.TempDir()
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(home, "proj"), 0o700); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAB_HOME", home)
	t.Setenv("FLEET_HOME", "")
	t.Setenv("MELD_HOME", "")
	t.Setenv("HOME", home)

	const hostWord = "_spec.rb=bundle exec rspec {files}"
	const ownWord = ".test.ts=vitest run {files}"
	if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(`{"test.by_name": ["`+hostWord+`"]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	// The project's own file layers over the host's: its words stand beside the host's.
	if err := os.WriteFile(filepath.Join(home, "proj", "settings.json"), []byte(`{"test.by_name": {"add": ["`+ownWord+`"], "drop": []}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	want := []string{hostWord, ownWord}
	if got := TestByNameWords("proj"); !reflect.DeepEqual(got, want) {
		t.Fatalf("TestByNameWords(proj) = %#v, want %#v", got, want)
	}
	// No project named, and a project whose own file sets no words: the host's words stand, its own layer is not read.
	if got := TestByNameWords(""); !reflect.DeepEqual(got, []string{hostWord}) {
		t.Fatalf("TestByNameWords() = %#v, want the host's %#v", got, []string{hostWord})
	}
	// A home whose files do not read is no answer: the built-in guess stands.
	if err := os.Remove(filepath.Join(home, "_global", "settings.json")); err != nil {
		t.Fatal(err)
	}
	if err := os.Remove(filepath.Join(home, "proj", "settings.json")); err != nil {
		t.Fatal(err)
	}
	if got := TestByNameWords("proj"); len(got) != 0 {
		t.Fatalf("TestByNameWords(proj) with no settings files = %#v, want no answer", got)
	}
}
