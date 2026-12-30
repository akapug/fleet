package fabd

import (
	"os"
	"path/filepath"
	"testing"
)

// danger: refusal: fabd.Caller sending old FLEET_CHAT_NAME after a live rename would cause refused job cancel/drain calls
func TestCallerResolvesRenamedSeat(t *testing.T) {
	home := t.TempDir()
	state := filepath.Join(home, "_global", ".state")
	if err := os.MkdirAll(state, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, "actors.json"),
		[]byte(`{"by_name":{"old-cancel":"a1"},"actors":{"a1":{"canonical_name":"new-cancel"}}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FLEET_CHAT_NAME", "old-cancel")
	got := Caller()
	if got["seat"] != "new-cancel" {
		t.Fatalf("Caller()[seat] = %v, want new-cancel", got["seat"])
	}
}
