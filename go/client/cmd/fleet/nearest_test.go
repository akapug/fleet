package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// fleet/643: a typo teaches the nearest served spelling without ever running it.
func TestUnknownCommandNearest(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, movedTable())
	for _, args := range [][]string{{"chat", "raed"}, {"chat", "raed", "--help"}, {"chatt"}, {"chatt", "--help"}} {
		t.Run(strings.Join(args, " "), func(t *testing.T) {
			home := t.TempDir()
			out, stderr, code := runEntry(t, home, entry, nil, args...)
			want := "fleet chat"
			if args[0] == "chat" {
				want += " read"
			}
			if code == 0 || out != "" || !strings.Contains(stderr, "Did you mean `"+want+"`?") {
				t.Fatalf("code=%d out=%q err=%q; want refusal suggesting %s", code, out, stderr, want)
			}
			if strings.Contains(stderr, "no answer") || strings.Contains(stderr, "connect") {
				t.Fatalf("replacement reached a service: %q", stderr)
			}
			if files, err := os.ReadDir(home); err != nil || len(files) != 0 {
				t.Fatalf("typo changed home: %v %v", files, err)
			}
		})
	}
}

func TestUnknownSubverbUnderRegisteredGroup(t *testing.T) {
	client := buildClient(t)
	table := movedTable()
	table["not_yet"] = map[string]any{"fleet chat seats": map[string]string{}}
	estate, _ := plantPair(t, client, table)
	entry := filepath.Join(estate, "releases", testNew, "bin", "fleetc")
	for _, c := range []struct {
		args []string
		code int
		hint bool
	}{
		{[]string{"chat", "raed"}, 3, true},
		{[]string{"chat", "raed", "--help"}, 3, true},
		{[]string{"chat", "zzzzzzzz", "--help"}, 3, false},
		{[]string{"zzzzzzzz", "--help"}, 3, false},
		{[]string{"chat", "seats", "--help"}, 0, false},
		{[]string{"dm", "some-seat", "--help"}, 0, false},
	} {
		args := append([]string{"routes", "diagnose", "fleet"}, c.args...)
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if code != c.code || strings.Contains(stderr, "Did you mean") != c.hint || c.code != 0 && out != "" {
			t.Errorf("%q: code=%d out=%q err=%q", c.args, code, out, stderr)
		}
	}
}

func TestMovedDomainRefusalNamesTheRead(t *testing.T) {
	table := &routeTable{Routes: map[string]string{"fleet chat frozen": "old"},
		Domains: map[string]routeDomain{"chat": {Prefix: "fleet chat", Bare: "fleet chat read"}}}
	line := registeredLine(table, t.TempDir(), "fleet", "fleet chat frozen", []string{"chat", "frozen"})
	if !strings.Contains(line, "The read command is `fleet chat read`") || strings.Count(line, "fleet chat read") != 1 {
		t.Fatal(line)
	}
	plain := registeredLine(&routeTable{Routes: map[string]string{"fleet chat frozen": "old"}},
		t.TempDir(), "fleet", "fleet chat frozen", []string{"chat", "frozen"})
	if strings.Contains(plain, "The read command is") {
		t.Fatal(plain)
	}
}

func TestSemanticNearestPlacement(t *testing.T) {
	release := t.TempDir()
	for _, c := range []struct {
		name   string
		routes map[string]string
		args   []string
		want   string
	}{
		{"unique", map[string]string{"fleet seat freeze": routeNew}, []string{"freeze"}, "fleet seat freeze"},
		{"long help", map[string]string{"fleet seat freeze": routeNew}, []string{"freeze", "--help"}, "fleet seat freeze"},
		{"short help", map[string]string{"fleet seat freeze": routeNew}, []string{"freeze", "-h"}, "fleet seat freeze"},
		{"ambiguous", map[string]string{"fleet seat list": routeNew, "fleet store list": routeNew}, []string{"list"}, ""},
		{"unavailable", map[string]string{"fleet seat freeze": "old"}, []string{"freeze"}, ""},
		{"no handler", map[string]string{"fleet chat freeze": routeNew}, []string{"freeze"}, ""},
		{"registered", map[string]string{"fleet seat freeze": routeNew, "fleet freeze": "old"}, []string{"freeze"}, ""},
		{"known parent", map[string]string{"fleet seat freeze": routeNew, "fleet chat read": routeNew}, []string{"chat", "freeze"}, ""},
		{"leaf payload", map[string]string{"fleet seat freeze": routeNew, "fleet dm": routeNew}, []string{"dm", "freeze"}, ""},
		{"nested leaf payload", map[string]string{"fleet seat freeze": routeNew, "fleet chat read": routeNew}, []string{"chat", "read", "freeze"}, ""},
		{"positional payload", map[string]string{"fleet seat freeze": routeNew}, []string{"someone", "freeze"}, ""},
		{"separator", map[string]string{"fleet seat freeze": routeNew}, []string{"--", "freeze"}, ""},
		{"flag value", map[string]string{"fleet seat freeze": routeNew}, []string{"--note", "freeze"}, ""},
		{"nonsense", map[string]string{"fleet seat freeze": routeNew}, []string{"zzzzzzzz"}, ""},
	} {
		t.Run(c.name, func(t *testing.T) {
			table := &routeTable{Routes: c.routes}
			if got := nearestCommand(table, release, "fleet", c.args); got != c.want {
				t.Errorf("%q: nearest=%q want=%q", c.args, got, c.want)
			}
		})
	}
}

func TestSemanticNearestRefusesWithoutRunning(t *testing.T) {
	client := buildClient(t)
	table := shippedTable(t)
	doc := map[string]any{"routes": table.Routes, "aliases": table.Aliases, "not_yet": table.NotYet,
		"domains": table.Domains, "services": table.Services}
	estate, entry := plantPair(t, client, doc)
	front := filepath.Join(estate, "releases", testNew, "bin", "fleetc")
	for _, c := range []struct {
		entry string
		args  []string
	}{
		{entry, []string{"freeze"}},
		{entry, []string{"freeze", "--help"}},
		{entry, []string{"freeze", "-h"}},
		{entry, []string{"help", "freeze"}},
		{front, []string{"routes", "diagnose", "fleet", "freeze", "--help"}},
	} {
		t.Run(strings.Join(c.args, " "), func(t *testing.T) {
			home := t.TempDir()
			out, stderr, code := runEntry(t, home, c.entry, nil, c.args...)
			if code != 3 || out != "" || !strings.Contains(stderr, "Did you mean `fleet seat freeze`?") ||
				!strings.Contains(stderr, "the suggested command was not run") {
				t.Fatalf("code=%d out=%q err=%q; want refusal suggesting fleet seat freeze", code, out, stderr)
			}
			if files, err := os.ReadDir(home); err != nil || len(files) != 0 {
				t.Fatalf("placement suggestion changed home: %v %v", files, err)
			}
		})
	}
}

func TestNearestUsesOnlyServedCatalog(t *testing.T) {
	table := &routeTable{Routes: map[string]string{"fleet chat read": routeNew, "fleet chat ready": "old",
		"fleet chat fake": routeNew, "fleet seat list": routeNew},
		Aliases: map[string][]string{"fleet chat reed": {"fleet", "chat", "read"}, "fleet chat freed": {"fleet", "chat", "fake"}}}
	release := t.TempDir()
	for _, c := range []struct {
		args []string
		want string
	}{
		{[]string{"chat", "raed"}, "fleet chat read"},
		{[]string{"chat", "raed", "--help"}, "fleet chat read"},
		{[]string{"chat", "readz"}, "fleet chat read"},
		{[]string{"chat", "ready"}, ""},
		{[]string{"chat", "fake"}, ""},
		{[]string{"chat", "reed"}, ""},
		{[]string{"seat", "raed"}, ""},
		{[]string{"chat", "raed", "--", "body"}, "fleet chat read"},
		{[]string{"chat", "raed", "-h"}, "fleet chat read"},
		{[]string{"chat", "fak"}, ""},
		{[]string{"chat", "zzzzzzzz"}, ""},
		{[]string{"chat", "read", "raed"}, ""},
		{[]string{"--", "chat", "raed"}, ""},
		{nil, ""},
	} {
		// Exercise the real refusal diagnostic in the integration test; catalog selection is pure.
		if got := nearestCommand(table, release, "fleet", c.args); got != c.want {
			t.Errorf("%q: nearest=%q want=%q", c.args, got, c.want)
		}
	}
	if got := nearestCommand(&routeTable{}, filepath.Join(release, "absent"), "fleet", []string{"chat"}); got != "" {
		t.Fatalf("empty catalog suggested %q", got)
	}
}
