package fabd

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"testing"
)

// danger: lost-data: a renamed repository's jobs go to another project, or to two by which program asks.
func TestARenamedRepositoryStaysItsProject(t *testing.T) {
	raw, err := os.ReadFile("testdata/same-address.json")
	if err != nil {
		t.Fatal(err)
	}
	var table struct {
		Cases []struct {
			Words []string
			First map[string]string
		}
		Refused []string
	}
	if err := json.Unmarshal(raw, &table); err != nil || len(table.Cases) == 0 || len(table.Refused) == 0 {
		t.Fatal(err, table)
	}
	for _, c := range table.Cases {
		for url, first := range c.First {
			if got := sameAddressOf(c.Words).First(NormalizeRemote(url)); got != first {
				t.Errorf("%s by %q is %s, want %s", url, c.Words, got, first)
			}
		}
	}
	for _, word := range table.Refused {
		if got := sameAddressOf([]string{word}); len(got) != 0 {
			t.Errorf("%q says %v", word, got)
		}
	}

	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	checkout := func(name, url string) string {
		dir := filepath.Join(home, name)
		for _, args := range [][]string{{"init", "-q", dir}, {"-C", dir, "remote", "add", "origin", url}} {
			if out, err := exec.Command("git", args...).CombinedOutput(); err != nil {
				t.Fatalf("git %q: %s", args, out)
			}
		}
		return dir
	}
	records := []RegistryRecord{{Key: "shop", Name: "shop", Path: checkout("shop", "https://github.com/Example/Shop.git")}}
	renamed := checkout("renamed", "https://github.com/example/store")
	if name, _ := MatchProject(records, renamed); name != "" {
		t.Fatalf("without the setting the new address is %q", name)
	}
	writeRouteFile(t, filepath.Join(home, "_global", "settings.json"), `{"projects.same_address": ["github.com/example/shop=github.com/example/store"]}`)
	if name, _ := MatchProject(records, renamed); name != "shop" {
		t.Fatalf("the new address is %q", name)
	}
	if name, _ := MatchProject(records, checkout("other", "https://github.com/example/kiosk")); name != "" {
		t.Fatalf("an address the setting does not name is %q", name)
	}
}

// danger: revert: a change that breaks the tests stays on main, for the engine's tests run as no project and never
// answer.
func TestTheLandingStoreOfOneOfTwoNamesIsThatProject(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	checkout := func(name string) string {
		dir := filepath.Join(home, name)
		for _, args := range [][]string{{"init", "-q", dir}, {"-C", dir, "remote", "add", "origin", "https://github.com/example/shop"}} {
			if out, err := exec.Command("git", args...).CombinedOutput(); err != nil {
				t.Fatalf("git %q: %s", args, out)
			}
		}
		return dir
	}
	records := []RegistryRecord{{Key: "demo", Name: "demo", Path: checkout("demo")}, {Key: "app", Name: "app", Path: checkout("app")}}
	for at, want := range map[string]string{"_global/land/demo": "demo", "_global/land/app": "app", "_global/land/kiosk": "", "land/demo": "", "clone": ""} {
		if name, _ := MatchProject(records, checkout(at)); name != want {
			t.Errorf("%s is %q, want %q", at, name, want)
		}
	}
}
