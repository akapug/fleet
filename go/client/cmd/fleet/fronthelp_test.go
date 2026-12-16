package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestProductCatalogUsesRoutesAndRealHandlers(t *testing.T) {
	release := t.TempDir()
	table := &routeTable{
		Routes:  map[string]string{"fleet chat read": "new", "fleet settings": "old", "fleet imaginary": "new", "fab run": "new", "fab land": "old", "lab eval": "new"},
		Aliases: map[string][]string{"land check": {"fab", "land"}, "land run": {"fab", "run"}},
	}
	fleet := productHelpAll(table, release, "fleet")
	for _, want := range []string{"fleet chat read", "[moved]", "fleet settings", "[unmoved: not in fleet 0.1 yet]", "fleet imaginary", "[unmoved: no compiled handler in this build]"} {
		if !strings.Contains(fleet, want) {
			t.Errorf("fleet catalog lacks %q: %s", want, fleet)
		}
	}
	// The default page lists what is served and collapses the rest into one line naming --help --all (fleet/naive-r7).
	short := productHelp(table, release, "fleet")
	if !strings.Contains(short, "  fleet chat read\n") || strings.Contains(short, "[moved") || strings.Contains(short, "[unmoved") ||
		!strings.Contains(short, "2 more registered fleet commands are not in fleet 0.1 yet") || !strings.Contains(short, "fleet --help --all lists") {
		t.Fatalf("default help is not served-first with one collapsed line: %s", short)
	}
	if strings.Contains(fleet, "  fab ") || strings.Contains(fleet, "  lab ") || strings.Contains(fleet, "  land ") {
		t.Fatalf("foreign product leaked into fleet catalog: %s", fleet)
	}
	if nativeRoute(release, "fab run") || strings.Contains(productHelp(table, release, "land"), "land run") {
		t.Fatal("missing native compute owner claimed as moved")
	}
	resolver := filepath.Join(release, fabcBinary) // the client the front's resolver execs
	if err := os.MkdirAll(filepath.Dir(resolver), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(resolver, []byte("fixture"), 0o644); err != nil {
		t.Fatal(err)
	}
	if nativeRoute(release, "fab run") {
		t.Fatal("non-executable native compute owner claimed as moved")
	}
	if err := os.Chmod(resolver, 0o755); err != nil {
		t.Fatal(err)
	}
	// An alias reads its target's route and handler; no alias is special.
	table.Aliases["fleet launch"] = []string{"fab", "run"}
	fleet = productHelpAll(table, release, "fleet")
	if !strings.Contains(fleet, "[moved; alias for fab run]") {
		t.Fatalf("alias did not read its target: %s", fleet)
	}
	if verb, _ := table.route("fleet", []string{"launch"}); verb != "" {
		t.Fatalf("ordinary alias metadata incidentally gained dispatch: %q", verb)
	}
	land := productHelpAll(table, release, "land")
	if !strings.Contains(land, "[moved; alias for fab run]") || !strings.Contains(land, "[unmoved: not in fleet 0.1 yet; alias for fab land]") {
		t.Fatalf("alias catalog did not use the target's route and handler: %s", land)
	}
	// A route change must change help without editing another command list.
	table.Routes["fleet chat read"] = "old"
	if routeStatus(table, release, "fleet chat read") != "unmoved: not in fleet 0.1 yet" {
		t.Fatal("help did not follow the route change")
	}
}

// TestDefaultHelpGroupsServedVerbsByWhatTheyActOn: served verbs come first, grouped by the word after the product; a word with
// one command of its own lists under "other"; every unmoved command is one counted line (fleet/naive-r7, about 180 lines).
func TestDefaultHelpGroupsServedVerbsByWhatTheyActOn(t *testing.T) {
	release := t.TempDir()
	table := &routeTable{Routes: map[string]string{
		"fleet chat read": "new", "fleet chat dm": "new", "fleet seat who": "new", "fleet seat list": "new", "fleet dm": "new",
		"fleet plan": "new", "fleet burn": "old", "fleet brief": "old", "fleet chat seats": "old",
	}}
	got := productHelp(table, release, "fleet")
	lines := strings.Split(got, "\n")
	at := func(want string) int {
		for i, line := range lines {
			if line == want || strings.HasPrefix(line, want+" ") {
				return i
			}
		}
		t.Fatalf("help lacks %q:\n%s", want, got)
		return -1
	}
	chat, seat, other := at(" chat:"), at(" seat:"), at(" other:")
	if !(chat < at("  fleet chat dm") && at("  fleet chat read") < seat && seat < at("  fleet seat list") && at("  fleet seat who") < other &&
		other < at("  fleet dm") && at("  fleet plan") < at("3 more registered fleet commands are not in fleet 0.1 yet:")) {
		t.Fatalf("served verbs are not grouped first:\n%s", got)
	}
	for _, unmoved := range []string{"fleet burn", "fleet brief", "fleet chat seats", "[unmoved"} {
		if strings.Contains(got, unmoved) {
			t.Fatalf("default help lists %q:\n%s", unmoved, got)
		}
	}
	all := productHelpAll(table, release, "fleet")
	for _, want := range []string{"fleet burn", "fleet brief", "fleet chat seats", "fleet chat read"} {
		if !strings.Contains(all, want) {
			t.Fatalf("--help --all lacks %q:\n%s", want, all)
		}
	}
	if !allHelp([]string{"--help", "--all"}) || !allHelp([]string{"help", "--all"}) || allHelp([]string{"--all"}) || allHelp([]string{"--help"}) {
		t.Fatal("--help --all spelling")
	}
}

func TestCompiledHandlerDiscoveryIsTheDispatchCatalog(t *testing.T) {
	catalog := compiledHandlers()
	expected := map[string]bool{}
	for verb, handler := range routeHandlers {
		if handler == nil {
			t.Fatalf("nil dispatch handler %q", verb)
		}
		expected[verb] = true
	}
	for verb, enabled := range frontEntrances {
		if !enabled {
			t.Fatalf("disabled entrance advertised %q", verb)
		}
		words := strings.Fields(verb)
		if len(words) < 2 {
			t.Fatalf("invalid front entrance %q", verb)
		}
		outcome := ownerSeatHandoff(words[0], append(words[1:], "--help"), &routeTable{})
		if !outcome.served || outcome.exit != 0 {
			t.Fatalf("front entrance not callable %q: %+v", verb, outcome)
		}
		expected[verb] = true
	}
	if len(catalog["front"]) != len(expected) || len(catalog["fab"]) != len(fabVerbs) || len(catalog["native"]) != len(nativeComputeVerbs) {
		t.Fatalf("catalog drift: %v", catalog)
	}
	seen := map[string]bool{}
	for _, verb := range catalog["front"] {
		if !expected[verb] {
			t.Fatalf("advertised nonexistent handler %q", verb)
		}
		if seen[verb] {
			t.Fatalf("duplicate front handler %q", verb)
		}
		seen[verb] = true
	}
}

func TestClientHelpIsLocalAndNeverAnUnknownVerb(t *testing.T) {
	client := buildClient(t)
	for _, word := range []string{"help", "--help", "-h"} {
		out, stderr, rc := runEntry(t, t.TempDir(), client, nil, word)
		if rc != 0 || stderr != "" || !strings.Contains(out, "usage: fleetc") || strings.Contains(out, "unknown verb") {
			t.Fatalf("%s: %d %q %q", word, rc, out, stderr)
		}
	}
	_, entry := plantPair(t, client, testTable("new"))
	out, stderr, rc := runEntry(t, t.TempDir(), entry, nil, "--help")
	if rc != 0 || stderr != "" || !strings.Contains(out, "fleet chat read") || strings.Contains(out, "old /") {
		t.Fatalf("front help ran the tripwire beside the release: %d %q %q", rc, out, stderr)
	}
}
