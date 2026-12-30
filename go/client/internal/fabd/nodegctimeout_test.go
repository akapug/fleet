package fabd

import (
	"os"
	"path/filepath"
	"testing"
)

func TestANodeGcWaitFollowsARaisedSettingForAGatewayOnlyBinding(t *testing.T) {
	home := t.TempDir()
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(`{"node.gc_timeout_s": 6}`), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FAB_HOME", home)
	t.Setenv("FLEET_HOME", "")
	t.Setenv("MELD_HOME", "")
	// A binding by the door: no socket at all, as the live fabd-client.json of our machines names.
	b := &Binding{Project: "p", Gateway: &Door{Host: "door.example", Port: "8724", User: "u"}}
	if got := nodeGCTimeout(b); got != 6_000_000_000 {
		t.Fatalf("nodeGCTimeout(gateway binding) = %v; want 6s the fab settings name", got)
	}
	// A setting of 0 or less is no bound, and a file that does not read is no bound: the built-in stands.
	if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(`{"node.gc_timeout_s": 0}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if got := nodeGCTimeout(b); got != nodeGCPassBound {
		t.Fatalf("nodeGCTimeout(zero setting) = %v; want the built-in %v", got, nodeGCPassBound)
	}
	if err := os.Remove(filepath.Join(home, "_global", "settings.json")); err != nil {
		t.Fatal(err)
	}
	if got := nodeGCTimeout(b); got != nodeGCPassBound {
		t.Fatalf("nodeGCTimeout(no settings file) = %v; want the built-in %v", got, nodeGCPassBound)
	}
}
