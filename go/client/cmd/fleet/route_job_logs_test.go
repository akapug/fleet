package main

import (
	"os"
	"path/filepath"
	"slices"
	"testing"
)

func TestNativeJobLogAliasesAreServedRoutes(t *testing.T) {
	release := t.TempDir()
	table := &routeTable{Routes: map[string]string{"fab tail": routeNew, "fab log": routeNew, "fab logs": routeNew}}
	// tail, log and logs each need the client the front's resolver execs. unserved reports each unreachable spelling,
	// not each missing file.
	wantUnavailable := []string{
		"fab log (no executable " + fabcBinary + ")",
		"fab logs (no executable " + fabcBinary + ")",
		"fab tail (no executable " + fabcBinary + ")",
	}
	requireUnavailable := func(t *testing.T) {
		t.Helper()
		bad := table.unserved(release)
		slices.Sort(bad)
		if !slices.Equal(bad, wantUnavailable) {
			t.Fatalf("each native job-log reader must refuse an unavailable resolver: got %v, want %v", bad, wantUnavailable)
		}
	}
	t.Run("missing-resolver", requireUnavailable)
	resolver := filepath.Join(release, fabcBinary)
	if err := os.MkdirAll(filepath.Dir(resolver), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(resolver, []byte("#!/bin/sh\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Run("non-executable-resolver", requireUnavailable)
	if err := os.Remove(resolver); err != nil {
		t.Fatal(err)
	}
	if err := os.Mkdir(resolver, 0o755); err != nil {
		t.Fatal(err)
	}
	t.Run("directory-is-not-a-resolver", requireUnavailable)
	if err := os.Remove(resolver); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(resolver, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if bad := table.unserved(release); len(bad) != 0 {
		t.Fatalf("native job-log readers missing from route catalog: %v", bad)
	}
	for _, verb := range []string{"tail", "log", "logs"} {
		got, route := table.route("fab", []string{verb, "job-finished"})
		if got != "fab "+verb || route != routeNew {
			t.Fatalf("%s routed as %q %q", verb, got, route)
		}
	}
}
