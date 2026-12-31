package main


import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// A folder of one project, registered by name, with the client root its fabd client lives under.
func plantNodeAddFolder(t *testing.T, home string) (checkout, own string) {
	t.Helper()
	checkout = filepath.Join(home, "dev", "project-b")
	if err := os.MkdirAll(checkout, 0o755); err != nil {
		t.Fatal(err)
	}
	if out, err := exec.Command("git", "init", "-q", checkout).CombinedOutput(); err != nil {
		t.Fatalf("git init: %v: %s", err, out)
	}
	global := filepath.Join(home, "_global")
	if err := os.MkdirAll(global, 0o755); err != nil {
		t.Fatal(err)
	}
	reg, err := json.Marshal(map[string]any{"projects": map[string]any{
		"project-b": map[string]any{"name": "project-b", "path": checkout, "kind": "git"},
	}})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(global, "registry.json"), reg, 0o600); err != nil {
		t.Fatal(err)
	}
	own = filepath.Join(home, "project-b", "fabd-client")
	if err := os.MkdirAll(own, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(own, routeClientFile), []byte("{}"), 0o644); err != nil {
		t.Fatal(err)
	}
	return checkout, own
}

func runFabIn(t *testing.T, home, entry, dir string, args ...string) (string, string, int) {
	t.Helper()
	cmd := exec.Command(entry, args...)
	cmd.Dir = dir
	cmd.Env = append([]string{"FAB_HOME=" + home, "FLEET_HOME=" + home}, startEnv...)
	var out, errb strings.Builder
	cmd.Stdout, cmd.Stderr = &out, &errb
	err := cmd.Run()
	if err != nil {
		var exit *exec.ExitError
		if !errors.As(err, &exit) {
			t.Fatalf("%v: %v: %s", args, err, errb.String())
		}
		return out.String(), errb.String(), exit.ExitCode()
	}
	return out.String(), errb.String(), 0
}

func TestNodeAddAsksWithTheFoldersOwnLoginWhateverTheProjectWordSays(t *testing.T) {
	client := buildClient(t)
	table := testTable("old")
	table["routes"] = map[string]string{"fab node add": "new"}
	estate, entry := plantPair(t, client, table)
	release := filepath.Join(estate, "releases", testNew)
	home := t.TempDir()
	plantResolver(t, release, home)
	if err := os.WriteFile(filepath.Join(release, fabcBinary), []byte("#!/bin/sh\necho \"fabc $FABD_CLIENT_ROOT $*\"\nexit 6\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	checkout, own := plantNodeAddFolder(t, home)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	// From no registered project's folder a node add says so and does not point at a --project word that cannot bind it.
	stray := filepath.Join(home, "dev", "stray")
	if err := os.MkdirAll(stray, 0o755); err != nil {
		t.Fatal(err)
	}
	_, errd, code := runFabIn(t, home, fab, stray, "node", "add", "box", "--ssh", "me@somewhere:2222", "--project", "project-b")
	if code != 2 || !strings.Contains(errd, "run it from the project's folder") || strings.Contains(errd, "name --project") {
		t.Errorf("fab node add from a stray folder: code %d err %q, want 2 naming the folder and not --project", code, errd)
	}
	for _, word := range []string{"project-b", "prj_00000000000000000000000000000000", "nonesuch-xyz-word"} {
		args := []string{"node", "add", "box", "--ssh", "me@somewhere:2222", "--project", word}
		out, errd, code := runFabIn(t, home, fab, checkout, args...)
		want := fmt.Sprintf("fabc %s node add box --ssh me@somewhere:2222 --project %s", own, word)
		if code != 6 || strings.TrimSpace(out) != want {
			t.Errorf("fab %v from the project-b folder: code %d out %q err %q, want 6 %q", args, code, out, errd, want)
		}
	}
}
