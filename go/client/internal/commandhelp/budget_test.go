package commandhelp

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"unicode/utf8"
)

type catalogEntry struct {
	Default any `json:"default"`
}

type catalogDoc struct {
	Parts []string                `json:"parts"`
	Keys  map[string]catalogEntry `json:"keys"`
}

// fleetd/defaults.json is an index of parts (fleetd/settings_catalog.py read_document): its keys live in the files it
// lists, each {"keys": {...}}, beside it.
func readCatalog(t *testing.T) catalogDoc {
	dir := filepath.Join("..", "..", "..", "fleetd")
	raw, err := os.ReadFile(filepath.Join(dir, "defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	var doc catalogDoc
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	if doc.Keys == nil {
		doc.Keys = map[string]catalogEntry{}
	}
	for _, name := range doc.Parts {
		raw, err := os.ReadFile(filepath.Join(dir, filepath.FromSlash(name)))
		if err != nil {
			t.Fatal(err)
		}
		var part catalogDoc
		if err := json.Unmarshal(raw, &part); err != nil {
			t.Fatal(err)
		}
		for key, entry := range part.Keys {
			doc.Keys[key] = entry
		}
	}
	return doc
}

func TestHelpDefaultsMatchCatalog(t *testing.T) {
	doc := readCatalog(t)
	b := DefaultBudget()
	if float64(b.Bytes) != doc.Keys["help.max_bytes"].Default || float64(b.Lines) != doc.Keys["help.max_lines"].Default {
		t.Fatalf("embedded settings drift: %+v", b)
	}
}

func TestHelpBudgetPlantAndTuning(t *testing.T) {
	b := Budget{256, 4}
	for _, plant := range []string{strings.Repeat("oversized ", 200), strings.Repeat("row\n", 200), strings.Repeat("界", 200), strings.Repeat("x\n", 3) + strings.Repeat("y", 300)} {
		if b.Fits(plant) {
			t.Fatal("oversized plant was not detected")
		}
		got := b.Render(plant)
		if !b.Fits(got) || !utf8.ValidString(got) || !strings.Contains(got, "Help abbreviated") {
			t.Fatalf("bad bounded page: %+v %q", Measure(got), got)
		}
	}
	raw := []byte(`{"other.key":"normal mixed override","help.max_bytes":300,"help.max_lines":6}`)
	if got := BudgetFrom(raw); got != (Budget{300, 6}) {
		t.Fatalf("tuning ignored: %+v", got)
	}
	for _, raw := range []string{`{`, `{"help.max_bytes":true}`, `{"help.max_bytes":300.5}`, `{"help.max_bytes":-1}`, `{"help.max_lines":0}`} {
		if got := BudgetFrom([]byte(raw)); got != DefaultBudget() {
			t.Fatalf("invalid tuning admitted: %s: %+v", raw, got)
		}
	}
	page := "usage: fleet example\nhelp\n"
	if b.Render(page) != page {
		t.Fatal("fitting page changed")
	}
}

func TestHelpBudgetUsesOnlyTheRedirectedFleetOverride(t *testing.T) {
	root := t.TempDir()
	t.Setenv("FLEET_HOME", root)
	dir := filepath.Join(root, "_global")
	if err := os.Mkdir(dir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "settings.json"), []byte(`{"help.max_bytes":512,"help.max_lines":5}`), 0600); err != nil {
		t.Fatal(err)
	}
	if got := LocalBudget(); got != (Budget{512, 5}) {
		t.Fatalf("wrong settings surface: %+v", got)
	}
}
