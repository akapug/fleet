package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/envhome"
)

func TestRegisteredFallsBackToFrontSocketOnEACCESAndFailsClosed(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("root bypasses 0000 file mode")
	}
	dir := t.TempDir()
	regPath := filepath.Join(dir, "registry.json")
	if err := os.WriteFile(regPath, []byte(`{"projects":{}}`), 0o000); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chmod(regPath, 0o600) })

	repoDir := filepath.Join(dir, "demo-repo")
	if err := os.MkdirAll(filepath.Join(repoDir, ".git"), 0o700); err != nil {
		t.Fatal(err)
	}

	payload := `[{"name":"demo","path":"` + repoDir + `"}]`
	sockPath, requests := attemptFront(t, []map[string]any{
		{"ok": true, "data": map[string]any{"rc": 0, "lines": []string{payload}, "notes": []string{}}},
	})

	t.Setenv("FLEETD_SOCK", sockPath)
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))

	state := &routeState{tree: dir, fabHome: filepath.Join(dir, "fab"), registry: regPath}
	got, err := state.registered()
	if err != nil {
		t.Fatalf("registered() via fleetd.sock fallback failed: %v", err)
	}
	if len(got) != 1 || got[0].name != "demo" || got[0].path != repoDir {
		t.Fatalf("registered() = %+v, want [{demo %s}]", got, repoDir)
	}
	proj, err := state.projectOf(repoDir)
	if err != nil || proj != "demo" {
		t.Fatalf("projectOf(%s) = %q, %v; want demo, nil", repoDir, proj, err)
	}
	req := <-requests
	if req["op"] != "cli.run" {
		t.Fatalf("fallback sent op %v, want cli.run", req["op"])
	}
	words, _ := req["words"].([]any)
	if len(words) != 4 || words[0] != "projects" || words[1] != "list" || words[2] != "--git-only" || words[3] != "--json" {
		t.Fatalf("fallback sent words %v, want [projects list --git-only --json]", req["words"])
	}
	if len(requests) != 0 {
		t.Fatalf("front socket called more than once (expected cached per routeState)")
	}

	// Fail closed when fleetd.sock is unreachable.
	t.Setenv("FLEETD_SOCK", filepath.Join(dir, "missing.sock"))
	closedState := &routeState{tree: dir, fabHome: filepath.Join(dir, "fab"), registry: regPath}
	if _, err := closedState.registered(); err == nil || !strings.Contains(err.Error(), "fleetd.sock") {
		t.Fatalf("expected fail-closed error mentioning fleetd.sock, got: %v", err)
	}

	// Isolated user with FAB_HOME=<user>/.fab resolves its own .fab even when FLEET_HOME points at main's estate.
	isoHome := filepath.Join(dir, "iso-user")
	mainHome := filepath.Join(dir, "main-user")
	wantFab := filepath.Join(isoHome, ".fab")
	isoFab, err := envhome.EnvMap(map[string]string{
		"HOME":       isoHome,
		"FLEET_HOME": filepath.Join(mainHome, ".fleet"),
		"FAB_HOME":   wantFab,
	}).FabHome()
	if err != nil || isoFab != wantFab {
		t.Fatalf("FabHome() = %q, %v; want %q", isoFab, err, wantFab)
	}
}
