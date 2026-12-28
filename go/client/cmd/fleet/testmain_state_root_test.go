package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/hookcount"
	"github.com/akapug/fleet/client/internal/sock"
)

func TestMainIsolatesStateRoot(t *testing.T) {
	if testStateHome == "" {
		t.Fatal("TestMain did not set testStateHome")
	}
	if got := os.Getenv("FLEET_HOME"); got != filepath.Join(testStateHome, ".fleet") {
		t.Fatalf("FLEET_HOME = %q, want under %q", got, testStateHome)
	}
	if got := os.Getenv("HOME"); got != testStateHome {
		t.Fatalf("HOME = %q, want %q", got, testStateHome)
	}
	for _, k := range []string{"FAB_HOME", "MELD_HOME", "FLEETD_SOCK", "FLEETD_KEY_FILE"} {
		if v := os.Getenv(k); v != "" {
			t.Fatalf("%s = %q, want unset by TestMain", k, v)
		}
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		t.Fatalf("envhome.GlobalDir: %v", err)
	}
	if !strings.HasPrefix(global, testStateHome+string(filepath.Separator)) {
		t.Fatalf("envhome.GlobalDir() = %q, escapes testStateHome %q", global, testStateHome)
	}
	socket := sock.Resolve()
	if !strings.HasPrefix(socket, testStateHome+string(filepath.Separator)) {
		t.Fatalf("sock.Resolve() = %q, escapes testStateHome %q", socket, testStateHome)
	}
	stateRoot := sock.StateRoot(socket)
	if err := os.MkdirAll(stateRoot, 0o755); err != nil {
		t.Fatalf("mkdir state root: %v", err)
	}
	hookcount.AppendDetail(socket, "fleet chat search", "client_refused", "no seat key")
	ledger := filepath.Join(stateRoot, "hooks-unanswered.jsonl")
	raw, err := os.ReadFile(ledger)
	if err != nil || !strings.Contains(string(raw), "client_refused") {
		t.Fatalf("expected isolated ledger write at %q, err=%v raw=%q", ledger, err, string(raw))
	}
	os.Remove(ledger)
}
