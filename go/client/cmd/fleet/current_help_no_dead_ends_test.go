package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// Unserved verbs must not appear in `fleet --help` or `fab --help`, and calling them must route to `not_yet`
// rather than dialing the front for a `not_implemented` dead end.
func TestHelpOmitsUnservedDeadEndsAndKeepsHandoff(t *testing.T) {
	release := t.TempDir()
	// Plant executable fabc-client so nativeRoute counts fabc verbs as reachable.
	fabcPath := filepath.Join(release, fabcBinary)
	if err := os.MkdirAll(filepath.Dir(fabcPath), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(fabcPath, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	unserved := []string{
		"fleet seat succeed",
		"fleet projects move",
		"fleet projects publish",
		"fleet codex pool",
		"fleet codex unpool",
	}
	table := &routeTable{
		Routes: map[string]string{
			"fleet handoff":         routeNew,
			"fleet handoff check":   routeNew,
			"fleet handoff recover": routeNew,
			"fleet handoff write":   routeNew,
			"fleet seat":            routeNew,
			"fleet projects":        routeNew,
			"fleet codex list":      routeNew,
		},
		NotYet: map[string]notYetRow{},
	}
	for _, verb := range unserved {
		if routeHandlers[verb] != nil {
			t.Errorf("%s still has a routeHandlers entry; remove unserved verbs from top help", verb)
		}
		table.NotYet[verb] = notYetRow{Owner: "test", Successor: "alternative"}
	}
	help := productHelp(table, release, "fleet")
	for _, verb := range unserved {
		if strings.Contains(help, "  "+verb+"\n") {
			t.Errorf("fleet --help must not list unserved verb %q:\n%s", verb, help)
		}
		parts := strings.Fields(verb)
		gotVerb, gotRoute := table.route(parts[0], parts[1:])
		if gotVerb != verb || gotRoute != routeNotYet {
			t.Errorf("route(%q) = (%q, %q); want (%q, %q)", verb, gotVerb, gotRoute, verb, routeNotYet)
		}
	}
	for _, want := range []string{"fleet handoff", "fleet handoff check", "fleet handoff recover", "fleet handoff write"} {
		if !strings.Contains(help, "  "+want+"\n") {
			t.Errorf("fleet --help missing %q:\n%s", want, help)
		}
	}
}
