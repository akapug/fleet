package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestCensusPublicReadHelpDoesNotMoveExecution(t *testing.T) {
	release := t.TempDir()
	binary := filepath.Join(release, fabcBinary)
	if err := os.MkdirAll(filepath.Dir(binary), 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(binary, []byte("tripwire"), 0700); err != nil {
		t.Fatal(err)
	}
	table := &routeTable{
		NotYet:  map[string]notYetRow{"fab task": {}},
		Aliases: map[string][]string{"fleet task": {"fab", "task"}},
	}
	cache := cachedHelp{Schema: 1, Pages: map[string]string{
		"fab task": "usage: fab task\n", "fab task priorities": "usage: fab task priorities\n",
		"fab task assign": "unqualified resident usage\n",
	}, NativeRead: []string{"fab task", "fab task priorities"}}
	raw, err := json.Marshal(cache)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, "help.json"), raw, 0600); err != nil {
		t.Fatal(err)
	}
	rows := map[string]helpPageRow{}
	for _, row := range helpCatalog(table, release) {
		rows[row.Command] = row
	}
	for _, command := range []string{"fab task", "fleet task", "fab task priorities"} {
		row := rows[command]
		if !row.HelpOnly || row.Kind != "parser" || !strings.HasPrefix(row.Status, "unmoved") || row.Raw.Bytes == 0 {
			t.Errorf("public help changed execution availability: %+v", row)
		}
	}
	if _, ok := rows["fab task assign"]; ok {
		t.Fatal("a resident page alone registered an unsupported read help ask")
	}
	if _, route := table.route("fab", []string{"task", "priorities"}); route != routeNotYet {
		t.Fatal("census changed dispatch")
	}
	if err := os.Remove(binary); err != nil {
		t.Fatal(err)
	}
	for _, row := range helpCatalog(table, release) {
		if row.HelpOnly {
			t.Errorf("missing read binary still claimed public help: %+v", row)
		}
	}
}

func TestUnknownSubcommandPreservesRetiredAndPositionalOwners(t *testing.T) {
	table, release := shippedTable(t), t.TempDir()
	if table.unknownSubcommand(release, "fleet seat", []string{"seat", "lisst", "--help"}) {
		t.Fatal("a bundle without owner provenance changed its original path")
	}
	cache := cachedHelp{Schema: 1, Pages: map[string]string{"fleet seat park": "usage: fleet seat park\n"},
		Declined: []string{"fleet seat adopt", "fleet seat help", "fleet seat rehome"}}
	raw, err := json.Marshal(cache)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, "help.json"), raw, 0600); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct {
		args []string
		want bool
	}{
		{[]string{"seat", "lisst"}, false},
		{[]string{"seat", "lisst", "--help"}, false},
		{[]string{"seat", "zzzz-unknown", "-h"}, false},
		{[]string{"seat", "--help", "lisst"}, false},
		{[]string{"seat", "-h", "zzzz-unknown"}, false},
		{[]string{"seat", "--help", "--", "lisst"}, false},
		{[]string{"seat", "--help", "park"}, false},
		{[]string{"seat", "--help", "adopt"}, false},
		{[]string{"seat", "help"}, false},
		{[]string{"seat", "help", "--help"}, false},
		{[]string{"seat", "adopt", "--help"}, false},
		{[]string{"seat", "rehome"}, false},
		{[]string{"seat", "park", "--help"}, false},
		{[]string{"seat", "park", "fixture-seat"}, false},
		{[]string{"seat", "--", "lisst"}, false},
		{[]string{"seat", "--help"}, false},
		{[]string{"seat", "mood", "sit", "--help"}, false},
	} {
		verb, _ := table.route("fleet", c.args)
		if got := table.unknownSubcommand(release, verb, c.args); got != c.want {
			t.Errorf("%q: unknown=%v want=%v", c.args, got, c.want)
		}
	}
}

func TestNativeReadHelpKeepsMoreSpecificOwners(t *testing.T) {
	table := &routeTable{Routes: map[string]string{"fab work": routeNew, "fab work peek": routeNew},
		Domains: map[string]routeDomain{"work": {Prefix: "fab work"}, "peek": {Prefix: "fab work peek"}},
		Scripts: map[string]string{"fab work peek": "scripts/peek.py"}}
	if !table.nativeReadHelp("fab", []string{"work", "list", "--help"}) {
		t.Fatal("native read help was lost")
	}
	if table.nativeReadHelp("fab", []string{"work", "peek", "--help"}) {
		t.Fatal("bare native read help intercepted a more-specific script owner")
	}
}

func TestNearestCensusUsesEveryServedCatalogIdentity(t *testing.T) {
	table, release := shippedTable(t), t.TempDir()
	for _, name := range []string{fabcBinary, bindHopFile} {
		path := filepath.Join(release, name)
		if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte("never executed"), 0700); err != nil {
			t.Fatal(err)
		}
	}
	checked := 0
	for _, product := range []string{"fleet", "fab", "land", "lab"} {
		rows := catalog(table, release, product)
		for command, status := range rows {
			words := strings.Fields(command)
			if !strings.HasPrefix(status, "moved") || len(words) < 2 || strings.HasPrefix(words[len(words)-1], "-") {
				continue
			}
			words[len(words)-1] += "x"
			asked := strings.Join(words, " ")
			registered := false
			for name := range rows {
				if name == asked || strings.HasPrefix(name, asked+" ") {
					registered = true
					break
				}
			}
			if registered {
				continue // a real spelling is never a typo
			}
			next := nearestCommand(table, release, product, words[1:])
			served := false
			for name, state := range rows {
				if next != "" && strings.HasPrefix(state, "moved") && (name == next || strings.HasPrefix(name, next+" ")) {
					served = true
					break
				}
			}
			if !served {
				t.Errorf("%q: nearest %q is not a served catalog identity/prefix", asked, next)
			}
			checked++
		}
	}
	if checked < 100 {
		t.Fatalf("vacuous nearest census: checked %d identities", checked)
	}
	t.Logf("HELP-NEAREST-CENSUS %d catalog identities", checked)
}

// An absent cache must not replace executable owners with a successful summary.
// Even with a cache, a node pin or positional payload is not a parser identity.
func TestOfflineHelpPreservesDispatchOwnersAndPayloads(t *testing.T) {
	release := t.TempDir()
	for _, name := range []string{fabcBinary, bindHopFile} {
		path := filepath.Join(release, name)
		if err := os.MkdirAll(filepath.Dir(path), 0700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte("tripwire"), 0700); err != nil {
			t.Fatal(err)
		}
	}
	table := &routeTable{Routes: map[string]string{
		"fab test": routeNew, "fab run": routeNew, "fleet pr": routeNew,
		"fleet land": routeNew, "fleet chat dm": routeNew, "fleet away": routeNew,
		"fleet store add": routeNew,
	}, Scripts: map[string]string{"fleet land": "scripts/land.py"}}
	for _, cached := range []bool{false, true} {
		if cached {
			if err := os.WriteFile(filepath.Join(release, "help.json"), []byte(`{"schema":1,"pages":{"fab run":"usage: fab run\n","fleet chat dm":"usage: fleet chat dm SEAT TEXT\n","fleet store":"usage: fleet store\n"}}`), 0600); err != nil {
				t.Fatal(err)
			}
		}
		for _, test := range []struct{ command, verb string }{
			{"fab test --help", "fab test"},
			{"fleet pr --help", "fleet pr"},
			{"fleet land --help", "fleet land"},
			{"fleet away --help", "fleet away"},
			{"fab node-a test --help", "fab run"},
			{"fleet chat dm target --help", "fleet chat dm"},
			{"fleet chat dm target -- --help", "fleet chat dm"},
		} {
			words := strings.Fields(test.command)
			if offlineHelp(table, release, words[0], test.verb, words[1:]) {
				t.Errorf("cached=%v: intercepted owner/payload %q", cached, test.command)
			}
		}
		if cached && !offlineHelp(table, release, "fleet", "fleet store add", []string{"store", "add", "--help"}) {
			t.Fatal("a leaf lost its parent's generated parser page")
		}
	}
}

func TestDoorHelpIsAParserPageNotASummary(t *testing.T) {
	table := &routeTable{Routes: map[string]string{"fleet door": routeNew}}
	release := t.TempDir()
	for _, row := range helpCatalog(table, release) {
		if row.Command == "fleet door" {
			if row.Kind != "parser" || row.Status != "moved" || !strings.Contains(row.Page, "usage: fleet door") {
				t.Fatalf("fleet door help row: %+v", row)
			}
			return
		}
	}
	t.Fatal("fleet door missing from the help catalog")
}
