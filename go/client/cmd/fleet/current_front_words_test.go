package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"testing"
)

func TestAWordUnderAFrontParsedVerbIsAskedOfTheFrontNotRefusedFromTheCache(t *testing.T) {
	release := t.TempDir()
	cache := cachedHelp{Schema: 1, Pages: map[string]string{"fleet seat park": "usage: fleet seat park\n"},
		Declined: []string{"fleet seat adopt"}}
	raw, err := json.Marshal(cache)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, "help.json"), raw, 0o600); err != nil {
		t.Fatal(err)
	}
	table := &routeTable{Routes: map[string]string{"fleet seat": routeNew},
		Domains: map[string]routeDomain{"seat": {Prefix: "fleet seat", Subcommands: true}}}
	if !frontParsesWords("fleet seat") {
		t.Fatal("fleet seat is not a front-parsed verb in this client: its words would be judged from the cache")
	}
	for _, words := range [][]string{
		{"seat", "close", "s1", "--because", "set down"},
		{"seat", "resume", "s1"},
		{"seat", "close", "--help"},
		{"seat", "lisst"},
	} {
		verb, route := table.route("fleet", words)
		if verb != "fleet seat" || route != routeNew {
			t.Fatalf("%q routes %q %q, want fleet seat new", words, verb, route)
		}
		if table.unknownSubcommand(release, verb, words) {
			t.Errorf("%q is refused here as unknown; the front parses fleet seat's words and must be asked", words)
		}
	}
}

// A verb this client does not hand to the front keeps the cache's local diagnostic: the class is the front's words only.
func TestAVerbNotServedByTheFrontKeepsTheCachesUnknownWord(t *testing.T) {
	release := t.TempDir()
	cache := cachedHelp{Schema: 1, Pages: map[string]string{"fleet current-no-front-verb park": "usage\n"},
		Declined: []string{"fleet current-no-front-verb adopt"}}
	raw, _ := json.Marshal(cache)
	if err := os.WriteFile(filepath.Join(release, "help.json"), raw, 0o600); err != nil {
		t.Fatal(err)
	}
	const verb = "fleet current-no-front-verb"
	if frontParsesWords(verb) {
		t.Fatalf("%s must not be front-parsed", verb)
	}
	table := &routeTable{Routes: map[string]string{verb: routeNew},
		Domains: map[string]routeDomain{"x": {Prefix: verb, Subcommands: true}}}
	if !table.unknownSubcommand(release, verb, []string{"current-no-front-verb", "lisst"}) {
		t.Fatal("a non-front verb lost its local unknown-word diagnostic")
	}
}
