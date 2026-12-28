package main

import (
	"encoding/json"
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/commandhelp"
)

func TestSourceFrontHelpBudgetAndOfflineResident(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join(testdir.Dir(t), routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var doc map[string]any
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	_, entry := plantPair(t, buildClient(t), doc)
	home := t.TempDir()
	dir := filepath.Join(home, "_global")
	if err := os.Mkdir(dir, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "settings.json"), []byte(`{"help.max_bytes":256,"help.max_lines":4}`), 0600); err != nil {
		t.Fatal(err)
	}
	budget := commandhelp.Budget{Bytes: 256, Lines: 4}
	for _, args := range [][]string{{"chat", "--help"}, {"help", "chat"}, {"chat", "wait", "--help"}, {"help", "chat", "wait"}, {"seat", "add", "--help"}, {"seat", "mood", "--help"}, {"seat", "rest", "--help"}, {"seat", "rest", "fixture-seat", "--owner-page", "--help"}} {
		out, stderr, code := runEntry(t, home, entry, []string{"FLEET_HOME=" + home, "FLEETD_SOCK=" + filepath.Join(home, "absent.sock")}, args...)
		if code != 0 || stderr != "" || !budget.Fits(out) || !strings.Contains(out, "usage:") || strings.Contains(out, "needs a seat key") {
			t.Errorf("%q: code=%d bytes=%d lines=%d out=%q err=%q", args, code, len(out), commandhelp.Measure(out).Lines, out, stderr)
		}
	}
}

func TestCensusKeepsTheExistingGroupedRootUnabridged(t *testing.T) {
	t.Setenv("FLEET_HOME", t.TempDir())
	table, release := shippedTable(t), t.TempDir()
	page := productHelp(table, release, "fleet")
	if !strings.Contains(page, "by what they act on") {
		t.Fatal("grouped root catalog disappeared")
	}
	for _, row := range helpCatalog(table, release) {
		if row.Command == "fleet help" {
			if row.Kind != "root" || row.Page != page || row.Raw != row.Rendered || row.Abbreviated {
				t.Fatalf("census rewrote the root catalog: %+v", row)
			}
			return
		}
	}
	t.Fatal("census omitted fleet help")
}
