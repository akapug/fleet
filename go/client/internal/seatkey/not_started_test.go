package seatkey

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The first start writes the key the installer's lines name. Before it a command said only that a file was missing.
func TestAMissingFirstKeySaysStartFleetdFirst(t *testing.T) {
	dir := t.TempDir()
	first := filepath.Join(dir, "admin-key.json")
	_, err := Load(first)
	if err == nil || !strings.Contains(err.Error(), "start `fleetd` first") || strings.Contains(err.Error(), "no such file") {
		t.Fatalf("before the first start: %v", err)
	}
	if !errors.Is(err, os.ErrNotExist) {
		t.Fatalf("a caller can no longer tell the key is missing: %v", err)
	}
	// Another seat's key, and a key lost from a home that has served, are not a start that is owed.
	if _, err := Load(filepath.Join(dir, "seat-a.json")); err == nil || strings.Contains(err.Error(), "fleetd") {
		t.Fatalf("a seat's own key: %v", err)
	}
	if err := os.WriteFile(filepath.Join(dir, "state.sqlite3"), nil, 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := Load(first); err == nil || strings.Contains(err.Error(), "first") {
		t.Fatalf("a home that has served: %v", err)
	}
}
