package fabd

import (
	"os"
	"path/filepath"
	"testing"
)

func TestLandingProjectResolvesWordsDelta(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	globalDir := filepath.Join(home, "_global")
	if err := os.MkdirAll(globalDir, 0o755); err != nil {
		t.Fatal(err)
	}
	raw := `{"land.next.on":{"add":["alpha","dropped"],"drop":["dropped"]},"land.next.projects":{"add":["alpha={\"trunk\":\"main\"}","dropped={\"trunk\":\"main\"}"],"drop":["dropped={\"trunk\":\"main\"}"]}}`
	if err := os.WriteFile(filepath.Join(globalDir, "settings.json"), []byte(raw), 0o600); err != nil {
		t.Fatal(err)
	}
	if !LandingProject("alpha") {
		t.Fatalf("expected LandingProject(alpha) = true under {add, drop} delta")
	}
	if LandingProject("dropped") {
		t.Fatalf("expected LandingProject(dropped) = false when dropped by delta")
	}
}
