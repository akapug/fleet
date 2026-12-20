package main

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestCurrentLandReportUsesOnlyTheReleaseFabHomeHelper(t *testing.T) {
	release := t.TempDir()
	bin := filepath.Join(release, "bin")
	if err := os.Mkdir(bin, 0700); err != nil {
		t.Fatal(err)
	}
	helper := filepath.Join(bin, "fleetd")
	script := "#!/bin/sh\n[ \"$1 $2\" = 'land-door report-fab-home' ] && printf '%s\\n' '\"/native/fab-home\"'\n"
	if err := os.WriteFile(helper, []byte(script), 0700); err != nil {
		t.Fatal(err)
	}
	got, err := currentReportFabHome(release)
	if got != "/native/fab-home" || err != nil {
		t.Fatalf("Fab home = %q, %v", got, err)
	}
	if err := os.WriteFile(helper, []byte("#!/bin/sh\nprintf '%s\\n' '\"relative\"'\n"), 0700); err != nil {
		t.Fatal(err)
	}
	if got, err := currentReportFabHome(release); got != "" || err == nil {
		t.Fatalf("relative helper output accepted: %q, %v", got, err)
	}
}

// The composed Go/Rust test: the writer's sibling .fab has a landed run and
// the legacy .fleet has a different, valid run. Starting no front is part of the contract.
func TestCurrentLandReportReadsTheNativeLedgerOffline(t *testing.T) {
	fleetd := os.Getenv("CURRENT_LAND_REPORT_TEST_FLEETD")
	if fleetd == "" {
		t.Skip("requires the Current fleetd built on this test tree")
	}
	home := t.TempDir()
	fleetHome := filepath.Join(home, ".fleet")
	repo := filepath.Join(home, "checkout")
	release := filepath.Join(home, "release")
	for _, dir := range []string{fleetHome, repo, filepath.Join(release, "bin")} {
		if err := os.MkdirAll(dir, 0700); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Symlink(fleetd, filepath.Join(release, "bin", "fleetd")); err != nil {
		t.Fatal(err)
	}
	t.Setenv("HOME", home)
	t.Setenv("FLEET_HOME", fleetHome)
	t.Setenv("FAB_HOME", "")
	t.Setenv("FLEETD_SOCK", filepath.Join(home, "no-front.sock"))
	for _, input := range []struct{ root, outcome string }{
		{fleetHome, "refused:push"},
		{filepath.Join(home, ".fab"), "landed"},
	} {
		dir := filepath.Join(landRepoStateDir(input.root, repo), ".state", "landfast")
		if err := os.MkdirAll(dir, 0700); err != nil {
			t.Fatal(err)
		}
		row := fmt.Sprintf(`{"ts":%d,"kind":"land","outcome":%q}`+"\n", time.Now().Unix(), input.outcome)
		if err := os.WriteFile(filepath.Join(dir, "land_runs.jsonl"), []byte(row), 0600); err != nil {
			t.Fatal(err)
		}
	}
	out, err := os.CreateTemp(home, "report-*")
	if err != nil {
		t.Fatal(err)
	}
	stdout := os.Stdout
	t.Cleanup(func() { os.Stdout = stdout })
	os.Stdout = out
	got := serveLandService([]string{"report", "--json", "--repo", repo}, routeCall{verb: "fleet land", release: release})
	os.Stdout = stdout
	if err := out.Close(); err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(out.Name())
	if err != nil {
		t.Fatal(err)
	}
	var report struct {
		Runs     int            `json:"runs"`
		Outcomes map[string]int `json:"outcomes"`
	}
	if err := json.Unmarshal(raw, &report); err != nil {
		t.Fatal(err)
	}
	if !got.served || got.exit != 0 || report.Runs != 1 || len(report.Outcomes) != 1 || report.Outcomes["landed"] != 1 {
		t.Fatalf("report did not read only the native Fab ledger: %+v, %s", got, raw)
	}
}
