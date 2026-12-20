package main

import (
	"os"
	"path/filepath"
	"testing"

	"github.com/akapug/fleet/client/internal/envhome"
)

func TestFabHomeDefaultAndSandbox(t *testing.T) {
	home := t.TempDir()
	fleet, fab := filepath.Join(home, ".fleet"), filepath.Join(home, ".fab")
	alias, sandbox := filepath.Join(home, "alias"), filepath.Join(home, "other", ".fleet")
	t.Setenv("HOME", home)
	t.Setenv("FAB_HOME", "")
	t.Setenv("FLEET_HOME", fleet)
	t.Setenv("MELD_HOME", sandbox)
	check := func(name, want string) {
		t.Helper()
		if got, err := envhome.FabHome(); got != want || (err != nil) != (want == "") {
			t.Errorf("%s: FabHome = %q, %v; want %q", name, got, err, want)
		}
	}
	check("absent default directory", fab)
	if err := os.Mkdir(fleet, 0700); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(fleet, alias); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_HOME", alias)
	check("default alias", fab)
	t.Setenv("FAB_HOME", "~/.fleet")
	check("explicit pin", fleet)
	if err := os.Unsetenv("FAB_HOME"); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_HOME", "~/other/../.fleet/")
	check("normalized default", fab)
	t.Setenv("FLEET_HOME", "")
	check("empty masks legacy", fab)
	if err := os.Unsetenv("FLEET_HOME"); err != nil {
		t.Fatal(err)
	}
	check("legacy sandbox", sandbox)
	t.Setenv("MELD_HOME", fleet)
	check("legacy default", fab)
	t.Setenv("FLEET_HOME", "~/other/.fleet")
	check("named sandbox", sandbox)
	t.Setenv("HOME", "")
	t.Setenv("FLEET_HOME", fleet)
	check("no known default", fleet)
	t.Setenv("FLEET_HOME", "")
	check("no home", "")
}
