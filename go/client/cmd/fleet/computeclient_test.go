package main

import (
	"os"
	"path/filepath"
	"slices"
	"testing"
)

// computeRelease is a release holding what computeDirect reads: the fleet catalog (index + part) and both clients.
func computeRelease(t *testing.T) string {
	t.Helper()
	release := t.TempDir()
	write := func(rel, body string, mode os.FileMode) {
		path := filepath.Join(release, rel)
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), mode); err != nil {
			t.Fatal(err)
		}
	}
	write("fleetd/defaults.json", `{"schema": 1, "parts": ["defaults.d/a.json", "defaults.d/f*.json"]}`, 0o644)
	write("fleetd/defaults.d/a.json", `{"keys": {"other.key": {"type": "int", "default": 1, "min": 0, "max": 9}}}`, 0o644)
	write("fleetd/defaults.d/fabd.json", `{"keys": {"fabd_route.unknown_exit": {"type": "int", "default": 90, "min": 1, "max": 255}}}`, 0o644)
	write("bin/fabc-client", "#!/bin/sh\n", 0o755)
	write("bin/fabc", "#!/bin/sh\n", 0o755)
	release, err := filepath.EvalSymlinks(release)
	if err != nil {
		t.Fatal(err)
	}
	return release
}

func computeEnv(env []string, name string) (string, bool) {
	value, ok := envLookup(env)(name)
	return value, ok
}

func TestComputeDirectHelpRunsItsClientWithNoResolution(t *testing.T) {
	release := computeRelease(t)
	t.Setenv("FLEET_HOME", t.TempDir())
	for _, line := range [][]string{{"test", "--help"}, {"build", "-h"}, {"job", "help"}, {"capacity", "--help"}, {"kill", "--help"}, {"nodes", "--help"}, {"artifacts", "--help"}} {
		binary, argv, env, refusal, ok := computeDirect(release, line, []string{"HOME=/h", "FABD_DIALECT=other"})
		if !ok || refusal != "" || binary != filepath.Join(release, "bin", "fabc-client") || !slices.Equal(argv[1:], line) {
			t.Fatalf("%v: binary %q argv %v refusal %q ok %v", line, binary, argv, refusal, ok)
		}
		if dialect, _ := computeEnv(env, "FABD_DIALECT"); dialect != "runner" {
			t.Fatalf("%v: dialect %q", line, dialect)
		}
		if exit, _ := computeEnv(env, "FABD_EXIT_UNKNOWN"); exit != "90" {
			t.Fatalf("%v: unknown exit %q", line, exit)
		}
		if _, bound := computeEnv(env, "FABD_CLIENT_ROOT"); bound {
			t.Fatalf("%v: a help ask bound a client root", line)
		}
	}
	// The Python client's verbs and words keep it (fabd/clientpick.py compiled).
	for _, line := range [][]string{{"test", "--input", "d", "--help"}, {"test", "--hub-port=1", "--help"}, {"run", "--state", "s", "--help"}} {
		if binary, _, _, _, ok := computeDirect(release, line, nil); !ok || binary != filepath.Join(release, "bin", "fabc") {
			t.Fatalf("%v: binary %q ok %v", line, binary, ok)
		}
	}
	if binary, _, _, _, _ := computeDirect(release, []string{"test", "--help"}, []string{"FAB_MIN_CORE_SPEED=2"}); binary != filepath.Join(release, "bin", "fabc") {
		t.Fatalf("FAB_MIN_CORE_SPEED kept the compiled client: %q", binary)
	}
}

func TestComputeDirectBoundCallsAndTheHopsShare(t *testing.T) {
	release := computeRelease(t)
	t.Setenv("FLEET_HOME", t.TempDir())
	_, _, env, _, ok := computeDirect(release, []string{"test", "--client-root", "/explicit", "--", "true"}, []string{"FABD_CLIENT_ROOT=/env"})
	if root, _ := computeEnv(env, "FABD_CLIENT_ROOT"); !ok || root != "/explicit" {
		t.Fatalf("explicit root: ok %v root %q", ok, root)
	}
	if _, _, env, _, ok := computeDirect(release, []string{"status"}, []string{"FABD_SOCKET=/s"}); !ok {
		t.Fatal("a socket-bound call went to the hop")
	} else if _, bound := computeEnv(env, "FABD_CLIENT_ROOT"); bound {
		t.Fatal("a socket-bound call grew a client root")
	}
	if _, _, _, refusal, ok := computeDirect(release, []string{"test", "--client-root", "--repo", "x"}, nil); !ok || refusal == "" {
		t.Fatalf("--client-root with no directory: refusal %q ok %v", refusal, ok)
	}
	// Unbound, or a help word that is the job's own (after --): the hop resolves it.
	for _, line := range [][]string{{"test", "--", "true"}, {"test", "--", "x", "--help"}, {"tail", "job_" + "ab"}} {
		if _, _, _, _, ok := computeDirect(release, line, []string{"FABD_PROJECT=p"}); ok {
			t.Fatalf("%v: served without the hop", line)
		}
	}
}

func TestComputeUnknownExitTakesOnlyALawfulOverride(t *testing.T) {
	release := computeRelease(t)
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o755); err != nil {
		t.Fatal(err)
	}
	for body, want := range map[string]int{
		`{"fabd_route.unknown_exit": 77}`: 77, `{"fabd_route.unknown_exit": 300}`: 90, `{"fabd_route.unknown_exit": 0}`: 90,
		`{"fabd_route.unknown_exit": 77.0}`: 90, `{"fabd_route.unknown_exit": true}`: 90, `{"fabd_route.unknown_exit": "77"}`: 90,
		`{}`: 90, `not json`: 90,
	} {
		if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), []byte(body), 0o644); err != nil {
			t.Fatal(err)
		}
		if got, err := computeUnknownExit(release); err != nil || got != want {
			t.Fatalf("%s: got %d (%v), want %d", body, got, err, want)
		}
	}
	if err := os.Remove(filepath.Join(release, "fleetd", "defaults.d", "fabd.json")); err != nil {
		t.Fatal(err)
	}
	if _, err := computeUnknownExit(release); err == nil {
		t.Fatal("a catalog shipping no key read a value")
	}
}
