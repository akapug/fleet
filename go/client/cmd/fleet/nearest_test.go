package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestUnknownCommandNearest(t *testing.T) {
	client := buildClient(t)
	_, entry := plantPair(t, client, movedTable())
	for _, c := range []struct {
		args []string
		want string // what the refusal names; a typo's nearest served spelling, a reading word the domain's read
		neverPost bool
		// noName: the answer names no command at all, as a mistyped verb whose body sinks the nearest search.
		noName bool
	}{
		{args: []string{"chat", "raed"}, want: "fleet chat read"},
		{args: []string{"chat", "raed", "--help"}, want: "fleet chat read"},
		{args: []string{"chatt"}, want: "fleet chat"},
		{args: []string{"chatt", "--help"}, want: "fleet chat"},
		{args: []string{"chat", "show", "7"}, want: "fleet chat read", neverPost: true},
		{args: []string{"chat", "list", "--room", "ops"}, want: "fleet chat read", neverPost: true},
		{args: []string{"chat", "history", "--room", "ops"}, want: "fleet chat read", neverPost: true},
		{args: []string{"chat", "ops", "hello"}, want: "fleet chat post --room ops hello"},
		// ... and a mistyped verb with a body is still a typo: it is never told to post.
		{args: []string{"chat", "raed", "7"}, noName: true, neverPost: true},
	} {
		t.Run(strings.Join(c.args, " "), func(t *testing.T) {
			home := t.TempDir()
			out, stderr, code := runEntry(t, home, entry, nil, c.args...)
			if !c.noName && !strings.Contains(stderr, "Did you mean `"+c.want+"`?") {
				t.Fatalf("code=%d out=%q err=%q; want refusal suggesting %s", code, out, stderr, c.want)
			}
			if c.noName && strings.Contains(stderr, "Did you mean") {
				t.Fatalf("code=%d err=%q; want no command named", code, stderr)
			}
			if c.neverPost && strings.Contains(stderr, "fleet chat post") {
				t.Fatalf("a reading answer named the writing verb: %q", stderr)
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

func TestUnknownWordIsSuggestedOnlyBySuffixOrDescription(t *testing.T) {
	// sleep and wake are served; their one-line descriptions hold "power", so a word no spelling reaches lists them.
	// owed is served too and is within two letters of "power", but its description does not hold "power", so it is
	// never named. staus reaches no spelling and no description, so nothing is named.
	table := &routeTable{
		Routes: map[string]string{"fab sleep": routeNew, "fab wake": routeNew, "fab owed": routeNew},
		Domains: map[string]routeDomain{
			"fab-sleep": {Prefix: "fab sleep", Doc: "independent power state, single off"},
			"fab-wake":  {Prefix: "fab wake", Doc: "power a node on and wait for ssh"},
			"fab-owed":  {Prefix: "fab owed", Doc: "what is owed"},
		},
	}
	// A fab verb is "moved" only where the release carries the fabc binary (nativeRoute); without it the catalog
	// lists none as moved and no suggestion is made at all.
	release := t.TempDir()
	if err := os.MkdirAll(filepath.Join(release, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, fabcBinary), []byte("#!/bin/sh\nexit 5\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct {
		args []string
		want string // the answer nearestCommand returns; "" means it names no suggestion at all
	}{
		{[]string{"power"}, "verbs whose description holds `power`: fab sleep, fab wake"},
		{[]string{"power", "--help"}, "verbs whose description holds `power`: fab sleep, fab wake"},
		{[]string{"staus"}, ""},
		{[]string{"staus", "--help"}, ""},
	} {
		t.Run(strings.Join(c.args, " "), func(t *testing.T) {
			if got := nearestCommand(table, release, "fab", c.args); got != c.want {
				t.Errorf("%q: nearest=%q want=%q", c.args, got, c.want)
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

func TestAReadingWordNamesNoForeignRead(t *testing.T) {
	table := &routeTable{Domains: map[string]routeDomain{"upstream-watch": {Prefix: "fleet", Reads: []string{"fleet upstream-watch"}}}}
	for _, words := range [][]string{{"project", "list"}, {"lane", "get", "x"}, {"nosuch", "show"}} {
		if got := readNext(table, "fleet", words); got != "" {
			t.Errorf("%q names %q; want no command", words, got)
		}
	}
}

func TestAWordServedUnderAnotherNameNamesItsCall(t *testing.T) {
	client := buildClient(t)
	table := movedTable()
	for _, verb := range []string{"fleet chat search", "fleet chat pending", "fleet store search", "fleet seat mood", "fleet seat list", "fleet beacons", "fleet team"} {
		table["routes"].(map[string]string)[verb] = "new"
	}
	_, entry := plantPair(t, client, table)
	for typed, want := range map[string]string{
		"chat grep landed now":        "fleet chat search landed now",
		"chat find landed":            "fleet chat search landed",
		"chat withdraw 1a2b3c4d":      "fleet chat pending --withdraw 1a2b3c4d",
		"chat thread 1a2b3c4d":        "fleet chat read --id 1a2b3c4d --full",
		"chat inbox":                  "fleet chat read --dm",
		"chat inbox --last 5":         "fleet chat read --dm --last 5",
		"chat log --room ops":         "fleet chat read --room ops",
		"store find an-id":            "fleet store search an-id",
		"mood show":                   "fleet seat mood",
		"agents --help":               "fleet seat list",
		"beacon status":               "fleet beacons",
		"rights":                      "fleet team PROJECT",
		"lead":                        "fleet team PROJECT",
		"chat ops hello":              "fleet chat post --room ops hello",
		"chat grepper-room good news": "fleet chat post --room grepper-room good news",
	} {
		_, stderr, code := runEntry(t, t.TempDir(), entry, nil, strings.Fields(typed)...)
		if code != 3 || !strings.Contains(stderr, "`"+want+"`") || !strings.Contains(stderr, "Nothing changed") {
			t.Errorf("fleet %s: want `%s`, got code %d %s", typed, want, code, stderr)
		}
		if strings.Count(stderr, "Did you mean") > 1 || (!strings.HasPrefix(want, "fleet chat post") && strings.Contains(stderr, "chat post")) {
			t.Errorf("fleet %s: one answer, and never a post for a word that reads: %s", typed, stderr)
		}
	}
}
