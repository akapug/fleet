package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestEvalAliasInventsNoHandler(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"].(map[string]string)["lab eval"] = "new"
	table["aliases"] = map[string][]string{"fleet eval": {"lab", "eval"}}
	home, fleet := plantPair(t, client, table)
	transport := filepath.Join(filepath.Dir(filepath.Dir(fleet)), "bin", "fleetc")
	out, stderr, rc := runEntry(t, home, transport, nil, "routes", "handlers")
	if rc != 0 || stderr != "" || !strings.Contains(out, `"lab eval"`) || strings.Contains(out, `"fleet eval"`) {
		t.Fatalf("alias invented a compiled handler: rc=%d out=%q err=%q", rc, out, stderr)
	}
	// `fleet eval` runs as lab eval, never the tripwire.
	out, stderr, rc = runEntry(t, home, fleet, nil, "eval", "list")
	if ranTripwire(out, rc) {
		t.Fatalf("alias ran the tripwire: rc=%d out=%q err=%q", rc, out, stderr)
	}
}

func TestNativeLabNeverFallsBackToOldEval(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"].(map[string]string)["lab eval"] = "new"
	table["domains"].(map[string]any)["eval"] = map[string]any{"prefix": "lab eval", "writer": "new", "reads": []string{"lab eval"}}
	home, fleetEntry := plantPair(t, client, table)
	lab := filepath.Join(filepath.Dir(fleetEntry), "lab")
	if err := os.Symlink("../bin/fleetc", lab); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{{"unknown"}, {}, {"eval", "status", "--campaign", "sample"}, {"eval", "run"}} {
		out, err, rc := runEntry(t, home, lab, nil, args...)
		if rc == 0 || rc == 7 || strings.Contains(out, "old ") || strings.Contains(err, "old release") {
			t.Fatalf("%v fell through or succeeded: rc=%d stdout=%q stderr=%q", args, rc, out, err)
		}
	}
	out, err, rc := runEntry(t, home, lab, nil, "--help")
	if rc != 0 || err != "" || !strings.Contains(out, "lab eval status") {
		t.Fatalf("help: %d %q %q", rc, out, err)
	}
	out, err, rc = runEntry(t, home, fleetEntry, nil, "lab", "eval")
	if rc != 3 || ranTripwire(out, rc) || !strings.Contains(err, "lab eval") {
		t.Fatalf("correction must teach, not execute: %d %q %q", rc, out, err)
	}
}
