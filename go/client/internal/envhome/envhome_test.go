package envhome

// Parity tests: every expected value below is derived by reading the
// Python source (fleet/home.py, fleet/envname.py, fab/fleetroots.py), not
// by running the Go code. The injectable environ keeps tests off the real
// process environment.

import (
	"strings"
	"testing"
)

func TestEnvRankOrder(t *testing.T) {
	cases := []struct {
		name string
		env  map[string]string
		arg  string // the name passed to Env (bare or FLEET_-prefixed)
		want string
		ok   bool
	}{
		{"both set", map[string]string{"FLEET_HOME": "/new", "MELD_HOME": "/old"}, "HOME", "/new", true},
		{"only legacy", map[string]string{"MELD_HOME": "/old"}, "HOME", "/old", true},
		{"only new", map[string]string{"FLEET_HOME": "/new"}, "HOME", "/new", true},
		{"neither", map[string]string{}, "HOME", "", false},
		{"prefixed name", map[string]string{"FLEET_HOME": "/p", "MELD_HOME": "/l"}, "FLEET_HOME", "/p", true},
		{"prefixed name legacy only", map[string]string{}, "FLEET_HOME", "", false},
		{"prefixed name reads MELD_FLEET_", map[string]string{"MELD_FLEET_HOME": "/lf", "MELD_HOME": "/l"}, "FLEET_HOME", "/lf", true},
		{"inherited loses to stamp", map[string]string{
			"FLEET_CELL_PROFILE": "seat", "FLEET_INHERITED_PROFILE": "machine"}, "CELL_PROFILE", "seat", true},
		{"inherited fills", map[string]string{"FLEET_INHERITED_PROFILE": "machine"}, "CELL_PROFILE", "machine", true},
		{"inherited is CELL_PROFILE only", map[string]string{
			"FLEET_INHERITED_PROFILE": "machine", "MELD_CELL_PROFILE": "old"}, "CELL_PROFILE", "machine", true},
		{"legacy beats nothing-inherited", map[string]string{"MELD_CELL_PROFILE": "old"}, "CELL_PROFILE", "old", true},
		{"empty string is a value", map[string]string{"FLEET_X": ""}, "X", "", true},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, ok := EnvMap(tc.env).Env(tc.arg, "")
			if got != tc.want || ok != tc.ok {
				t.Fatalf("Env(%q) = %q,%v want %q,%v", tc.arg, got, ok, tc.want, tc.ok)
			}
		})
	}
}

func TestEnvPrefixedNameReadsMELDFleetHome(t *testing.T) {
	r := EnvMap(map[string]string{"MELD_FLEET_HOME": "/prefixed-legacy", "MELD_HOME": "/right"})
	got, ok := r.Env("FLEET_HOME", "")
	if got != "/prefixed-legacy" || !ok {
		t.Fatalf("Env(FLEET_HOME) = %q,%v want /prefixed-legacy,true", got, ok)
	}
	got, ok = r.Env("HOME", "")
	if got != "/right" || !ok {
		t.Fatalf("Env(HOME) = %q,%v want /right,true", got, ok)
	}
	if n := EnvNames("FLEET_HOME"); strings.Join(n, ",") != "FLEET_FLEET_HOME,MELD_FLEET_HOME" {
		t.Fatalf("EnvNames(FLEET_HOME) = %v", n)
	}
}

func TestEnvDefault(t *testing.T) {
	r := EnvMap(map[string]string{})
	// No rung speaks -> (def, false): ok reports the ENV spoke, not that
	// a usable value came back.
	if got, ok := r.Env("NOPE", "dflt"); got != "dflt" || ok {
		t.Fatalf("Env default = %q,%v want dflt,false", got, ok)
	}
}

func TestEnvNames(t *testing.T) {
	got := EnvNames("HOME")
	want := []string{"FLEET_HOME", "MELD_HOME"}
	if strings.Join(got, ",") != strings.Join(want, ",") {
		t.Fatalf("EnvNames = %v want %v", got, want)
	}
}

func TestUserHome(t *testing.T) {
	if got, err := EnvMap(map[string]string{"HOME": "/h"}).UserHome(); err != nil || got != "/h" {
		t.Fatalf("UserHome = %q,%v", got, err)
	}
	if got, err := EnvMap(map[string]string{"HOME": ""}).UserHome(); err != nil || got != "/" {
		t.Fatalf("UserHome HOME-empty = %q,%v want \"/\"", got, err)
	}
	if got, err := EnvMap(map[string]string{"HOME": "/h/"}).UserHome(); err != nil || got != "/h" {
		t.Fatalf("UserHome HOME-slash = %q,%v want /h", got, err)
	}
	// expanduser("~/x") shape through expandUser directly — including the
	// rstrip("/") tail: HOME="/h/" still answers "/h/sub".
	if got := expandUser("~/sub", map[string]string{"HOME": "/h"}); got != "/h/sub" {
		t.Fatalf("expandUser = %q", got)
	}
	if got := expandUser("~/sub", map[string]string{"HOME": "/h/"}); got != "/h/sub" {
		t.Fatalf("expandUser trailing-slash home = %q want /h/sub", got)
	}
	if got := expandUser("~nosuchuserzz/sub", map[string]string{"HOME": "/h"}); got != "~nosuchuserzz/sub" {
		t.Fatalf("expandUser unknown user = %q, want literal", got)
	}
}

func TestFleetHomeResolution(t *testing.T) {
	cases := []struct {
		name string
		env  map[string]string
		want string
	}{
		{"FLEET_HOME wins", map[string]string{"FLEET_HOME": "/fleet", "HOME": "/h"}, "/fleet"},
		{"MELD_HOME legacy", map[string]string{"MELD_HOME": "/old", "HOME": "/h"}, "/old"},
		{"FLEET_HOME beats MELD_HOME", map[string]string{
			"FLEET_HOME": "/new", "MELD_HOME": "/old", "HOME": "/h"}, "/new"},
		{"default is ~/.fleet", map[string]string{"HOME": "/h"}, "/h/.fleet"},
		// env("HOME") unset/empty -> default_home. NOTE: an EMPTY
		// FLEET_HOME is still "set" for env() (ok=true) — Python's
		// `if override:` treats "" as falsy and falls to default_home.
		{"empty FLEET_HOME falls through", map[string]string{"FLEET_HOME": "", "HOME": "/h"}, "/h/.fleet"},
		{"tilde in override", map[string]string{"FLEET_HOME": "~/fleet", "HOME": "/h"}, "/h/fleet"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := EnvMap(tc.env).FleetHome()
			if err != nil {
				t.Fatalf("FleetHome: %v", err)
			}
			if got != tc.want {
				t.Fatalf("FleetHome = %q want %q", got, tc.want)
			}
		})
	}
}

func TestFabHomeLegs(t *testing.T) {
	t.Run("FAB_HOME env pins", func(t *testing.T) {
		r := EnvMap(map[string]string{"FAB_HOME": "/fabroot", "HOME": "/h"})
		got, err := r.FabHome()
		if err != nil || got != "/fabroot" {
			t.Fatalf("FabHome = %q,%v", got, err)
		}
	})
	t.Run("sandboxed fleet home wins over marker", func(t *testing.T) {
		r := EnvMap(map[string]string{"FLEET_HOME": "/sandbox", "HOME": "/h"})
		got, err := r.FabHome()
		if err != nil || got != "/sandbox" {
			t.Fatalf("FabHome = %q,%v want /sandbox", got, err)
		}
	})
	t.Run("ordinary default root", func(t *testing.T) {
		r := EnvMap(map[string]string{"HOME": "/h"})
		got, err := r.FabHome()
		if err != nil || got != "/h/.fab" {
			t.Fatalf("FabHome = %q,%v want /h/.fab", got, err)
		}
	})
}

func TestPathHelpers(t *testing.T) {
	r := EnvMap(map[string]string{"HOME": "/h", "FLEET_HOME": "/fleet"})
	cases := []struct {
		name string
		got  func() (string, error)
		want string
	}{
		{"GlobalDir", r.GlobalDir, "/fleet/_global"},
		{"FabGlobalDir", r.FabGlobalDir, "/fleet/_global"}, // sandbox leg: fab_home == fleet_home
		{"FabStateDir", r.FabStateDir, "/fleet/_global/.state"},
		{"RegistryPath", r.RegistryPath, "/fleet/_global/registry.json"},
		{"AuthoredPath", r.AuthoredPath, "/fleet/_global/registry-authored.json"},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			got, err := tc.got()
			if err != nil {
				t.Fatalf("%v", err)
			}
			if got != tc.want {
				t.Fatalf("%s = %q want %q", tc.name, got, tc.want)
			}
		})
	}
}

func TestNormpathParity(t *testing.T) {
	// posixpath.normpath ground truth, measured against CPython — the
	// shapes abspath depends on. Note: NO trailing-slash
	// preservation ("/a/b/" -> "/a/b", "a/." -> "a", "a/.." -> ".").
	cases := map[string]string{
		"":         ".",
		".":        ".",
		"/":        "/",
		"//":       "//",
		"///":      "/",
		"/a/b/":    "/a/b",
		"a//b":     "a/b",
		"a/./b":    "a/b",
		"a/../b":   "b",
		"/a/../b":  "/b",
		"../a":     "../a",
		"/../a":    "/a",
		"a/.":      "a",
		"a/..":     ".",
		"./a":      "a",
		"a/b/..":   "a",
		"a//":      "a",
		"/.":       "/",
		"/..":      "/",
		"a/./":     "a",
		"x//..//y": "y",
	}
	for in, want := range cases {
		if got := normpath(in); got != want {
			t.Errorf("normpath(%q) = %q want %q", in, got, want)
		}
	}
}

func TestJoinParity(t *testing.T) {
	// posixpath.join ground truth, measured against CPython: a trailing
	// "" component leaves a trailing "/", "a//" survives mid-path, and a
	// "/"-leading component resets.
	cases := []struct {
		elem []string
		want string
	}{
		{[]string{"a", ""}, "a/"},
		{[]string{"", "x"}, "x"},
		{[]string{"a", "", "b"}, "a/b"},
		{[]string{"/a", ""}, "/a/"},
		{[]string{"", ""}, ""},
		{[]string{"a", "/", "b"}, "/b"},
		{[]string{"~/x", "y"}, "~/x/y"},
		{[]string{"a//", "b"}, "a//b"},
		{[]string{"/fleet", "_global", "dom"}, "/fleet/_global/dom"},
	}
	for _, tc := range cases {
		if got := join(tc.elem...); got != tc.want {
			t.Errorf("join%q = %q want %q", tc.elem, got, tc.want)
		}
	}
}
