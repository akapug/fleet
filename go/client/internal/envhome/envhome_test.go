package envhome

// Parity tests: every expected value below is derived by reading the
// Python source (fleet/home.py, fleet/envname.py, fab/fleetroots.py), not
// by running the Go code. The injectable environ keeps tests off the real
// process environment.

import (
	"os"
	"os/user"
	"path/filepath"
	"strconv"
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
		// home.py:172-177 + envname.py:115-124: FLEET_ first.
		{"both set", map[string]string{"FLEET_HOME": "/new", "MELD_HOME": "/old"}, "HOME", "/new", true},
		{"only legacy", map[string]string{"MELD_HOME": "/old"}, "HOME", "/old", true},
		{"only new", map[string]string{"FLEET_HOME": "/new"}, "HOME", "/new", true},
		{"neither", map[string]string{}, "HOME", "", false},
		// envname.py:111-124 strips FLEET_ for rungs 1-2, but home.py:176
		// concatenates MELD_ onto the ORIGINAL name — env("FLEET_HOME")
		// reads MELD_FLEET_HOME, never MELD_HOME.
		{"prefixed name", map[string]string{"FLEET_HOME": "/p", "MELD_HOME": "/l"}, "FLEET_HOME", "/p", true},
		{"prefixed name legacy only", map[string]string{}, "FLEET_HOME", "", false},
		{"prefixed name reads MELD_FLEET_", map[string]string{"MELD_FLEET_HOME": "/lf", "MELD_HOME": "/l"}, "FLEET_HOME", "/lf", true},
		// envname.py:71-78 INHERITED: FLEET_INHERITED_PROFILE fills
		// CELL_PROFILE only when FLEET_CELL_PROFILE is unset.
		{"inherited loses to stamp", map[string]string{
			"FLEET_CELL_PROFILE": "seat", "FLEET_INHERITED_PROFILE": "machine"}, "CELL_PROFILE", "seat", true},
		{"inherited fills", map[string]string{"FLEET_INHERITED_PROFILE": "machine"}, "CELL_PROFILE", "machine", true},
		{"inherited is CELL_PROFILE only", map[string]string{
			"FLEET_INHERITED_PROFILE": "machine", "MELD_CELL_PROFILE": "old"}, "CELL_PROFILE", "machine", true},
		// home.py:176: the MELD_ rung comes AFTER the inherited rung.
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
	// The subtle one, verified against home.py:172-177: envname.get
	// strips FLEET_ for its own rungs, but home.py's legacy rung is
	// `os.environ.get(LEGACY_ENV_PREFIX + name)` on the ORIGINAL
	// argument — so env("FLEET_HOME") reads MELD_FLEET_HOME (a name no
	// launcher sets), NOT MELD_HOME. env("HOME") reads MELD_HOME.
	r := EnvMap(map[string]string{"MELD_FLEET_HOME": "/prefixed-legacy", "MELD_HOME": "/right"})
	got, ok := r.Env("FLEET_HOME", "")
	if got != "/prefixed-legacy" || !ok {
		t.Fatalf("Env(FLEET_HOME) = %q,%v want /prefixed-legacy,true", got, ok)
	}
	got, ok = r.Env("HOME", "")
	if got != "/right" || !ok {
		t.Fatalf("Env(HOME) = %q,%v want /right,true", got, ok)
	}
	// EnvNames keeps the same original-name concat (home.py:184):
	// env_names("FLEET_HOME") names FLEET_FLEET_HOME/MELD_FLEET_HOME.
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

func TestEnvPair(t *testing.T) {
	cases := []struct {
		name         string
		env          map[string]string
		wantV, wantC string
		wantOK       bool
	}{
		// home.py:235-238: the FLEET_ pair answers atomically.
		{"fleet pair", map[string]string{"FLEET_A": "1", "FLEET_B": "2"}, "1", "2", true},
		// A preferred FLEET_ value never inherits stale MELD_ provenance.
		{"fleet value, legacy companion ignored", map[string]string{
			"FLEET_A": "1", "MELD_B": "stale"}, "1", "", true},
		// home.py:239-240: no FLEET_ value -> the whole MELD_ pair.
		{"legacy pair", map[string]string{"MELD_A": "1", "MELD_B": "2"}, "1", "2", true},
		// Neither namespace speaks.
		{"neither", map[string]string{}, "", "", false},
		// Python returns the pair unconditionally: a set companion beside
		// an unset value still answers ("", companion, true).
		{"companion only", map[string]string{"FLEET_B": "2"}, "", "", false},
		{"legacy companion only", map[string]string{"MELD_B": "2"}, "", "2", true},
		// env_pair does NOT apply envname.get's INHERITED rung.
		{"inherited not read", map[string]string{"FLEET_INHERITED_PROFILE": "m"}, "", "", false},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			arg1, arg2 := "A", "B"
			if tc.name == "inherited not read" {
				arg1, arg2 = "CELL_PROFILE", "X"
			}
			v, c, ok := EnvMap(tc.env).EnvPair(arg1, arg2)
			if v != tc.wantV || c != tc.wantC || ok != tc.wantOK {
				t.Fatalf("EnvPair = %q,%q,%v want %q,%q,%v", v, c, ok, tc.wantV, tc.wantC, tc.wantOK)
			}
		})
	}
}

func TestUserHome(t *testing.T) {
	// home.py:676-680 + posixpath.expanduser: $HOME wins; the account
	// database is the fallback (covered implicitly — every test env sets
	// HOME).
	if got, err := EnvMap(map[string]string{"HOME": "/h"}).UserHome(); err != nil || got != "/h" {
		t.Fatalf("UserHome = %q,%v", got, err)
	}
	// expanduser("~") with HOME="" is "/", NOT "": posixpath.py:280's
	// `(userhome + path[i:]) or sep` answers sep on the empty sum. And the
	// resolved home is rstrip("/")'d, so "/h/" answers "/h".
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
		// home.py:600-607 _fleet_root: env("HOME") -> abspath(expanduser).
		{"FLEET_HOME wins", map[string]string{"FLEET_HOME": "/fleet", "HOME": "/h"}, "/fleet"},
		{"MELD_HOME legacy", map[string]string{"MELD_HOME": "/old", "HOME": "/h"}, "/old"},
		{"FLEET_HOME beats MELD_HOME", map[string]string{
			"FLEET_HOME": "/new", "MELD_HOME": "/old", "HOME": "/h"}, "/new"},
		// home.py:753-757 default_home -> install_root(user_home) = ~/.fleet.
		{"default is ~/.fleet", map[string]string{"HOME": "/h"}, "/h/.fleet"},
		// env("HOME") unset/empty -> default_home. NOTE: an EMPTY
		// FLEET_HOME is still "set" for env() (ok=true) — Python's
		// `if override:` treats "" as falsy and falls to default_home.
		{"empty FLEET_HOME falls through", map[string]string{"FLEET_HOME": "", "HOME": "/h"}, "/h/.fleet"},
		// abspath+expanduser on the override (home.py:606).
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

func TestRootMarkerResolution(t *testing.T) {
	// ROOT_MARKER (fleetroots.py:48) is ".root-established"; FLEET_ROOT is
	// ".fleet" (fleetroots.py:50); FAB_ROOT is ".fab" (home.py:483).
	if RootMarker != ".root-established" || FleetRoot != ".fleet" || FabRoot != ".fab" {
		t.Fatalf("constants drifted: %q %q %q", RootMarker, FleetRoot, FabRoot)
	}

	tmp := t.TempDir()
	// default_home/install_root are pure joins — the marker only matters
	// to Python's retired_pin/fab_home legs, which stat it. Here we pin
	// the join shape the marker sits under.
	est := filepath.Join(tmp, ".fleet")
	marker := filepath.Join(est, RootMarker)
	if err := os.MkdirAll(est, 0o755); err != nil {
		t.Fatal(err)
	}
	if f, err := os.Create(marker); err != nil {
		t.Fatal(err)
	} else {
		f.Close()
	}
	if _, err := os.Stat(marker); err != nil {
		t.Fatalf("marker absent: %v", err)
	}
	// established_root(<base>, ".fab") is the fab marker leg's shape.
	if got := EstablishedRoot(tmp, FabRoot); got != filepath.Join(tmp, ".fab") {
		t.Fatalf("EstablishedRoot = %q", got)
	}
}

func TestFabHomeLegs(t *testing.T) {
	// home.py:787-805, client-safe legs only.
	t.Run("FAB_HOME env pins", func(t *testing.T) {
		r := EnvMap(map[string]string{"FAB_HOME": "/fabroot", "HOME": "/h"})
		got, err := r.FabHome()
		if err != nil || got != "/fabroot" {
			t.Fatalf("FabHome = %q,%v", got, err)
		}
	})
	t.Run("sandboxed fleet home wins over marker", func(t *testing.T) {
		// home.py:795-796: env("HOME") set -> fleet_home() (fab stays
		// inside the sandbox estate).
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
		{"StateDir", r.StateDir, "/fleet/_global/.state"},
		{"FabGlobalDir", r.FabGlobalDir, "/fleet/_global"}, // sandbox leg: fab_home == fleet_home
		{"FabStateDir", r.FabStateDir, "/fleet/_global/.state"},
		{"ProjectDir", func() (string, error) { return r.ProjectDir("proj") }, "/fleet/proj"},
		{"FabProjectDir", func() (string, error) { return r.FabProjectDir("proj") }, "/fleet/proj"},
		{"RuntimePath", func() (string, error) { return r.RuntimePath("dom", nil) }, "/fleet/_global/dom"},
		{"RuntimeEntry", func() (string, error) { return r.RuntimeEntry("dom", "a", "b") }, "/fleet/_global/dom/a/b"},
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
	// project_entry owner table (home.py:1442-1452).
	if got, err := r.ProjectEntry("p", "fleet", "s"); err != nil || got != "/fleet/p/s" {
		t.Fatalf("ProjectEntry fleet = %q,%v", got, err)
	}
	if got, err := r.ProjectEntry("p", "fab", "s"); err != nil || got != "/fleet/p/s" {
		t.Fatalf("ProjectEntry fab = %q,%v (sandbox leg)", got, err)
	}
	if _, err := r.ProjectEntry("p", "bogus"); err == nil {
		t.Fatal("ProjectEntry bogus owner: want error (Python KeyError)")
	}
	for _, bad := range []string{"", ".", "..", "a/b", `a\b`, "../escape", "../../etc/passwd", "/etc/passwd"} {
		bad := bad
		t.Run("refuse "+strconv.Quote(bad), func(t *testing.T) {
			if _, err := r.ProjectDir(bad); err == nil {
				t.Fatalf("ProjectDir(%q): want traversal error", bad)
			}
			if _, err := r.FabProjectDir(bad); err == nil {
				t.Fatalf("FabProjectDir(%q): want traversal error", bad)
			}
			if _, err := r.ProjectEntry(bad, "fleet", "s"); err == nil {
				t.Fatalf("ProjectEntry(%q, fleet, s): want traversal error", bad)
			}
			if _, err := r.ProjectEntry("p", "fleet", bad); err == nil {
				t.Fatalf("ProjectEntry(p, fleet, %q): want traversal error", bad)
			}
		})
	}
	// Control: a legitimate nested path still resolves, one segment per part.
	if got, err := r.ProjectEntry("p", "fleet", "a", "b"); err != nil || got != "/fleet/p/a/b" {
		t.Fatalf("ProjectEntry(p, fleet, a, b) = %q,%v; a nested path must still work", got, err)
	}
	// cache_dir: env wins, else ~/.cache/fleet — NO rename leg.
	if got, err := EnvMap(map[string]string{"HOME": "/h", "FLEET_CACHE_DIR": "/c"}).CacheDir(); err != nil || got != "/c" {
		t.Fatalf("CacheDir env = %q,%v", got, err)
	}
	if got, err := EnvMap(map[string]string{"HOME": "/h"}).CacheDir(); err != nil || got != "/h/.cache/fleet" {
		t.Fatalf("CacheDir default = %q,%v", got, err)
	}
	if got, err := EnvMap(map[string]string{"HOME": "/h", "FLEET_CACHE_DIR": ""}).CacheDir(); err != nil || got != "/h/.cache/fleet" {
		t.Fatalf("CacheDir empty env = %q,%v", got, err)
	}
}

func TestScanRoots(t *testing.T) {
	// home.py:1424-1426: FLEET_SCAN_ROOTS read DIRECTLY (no MELD_ rung),
	// colon-separated; unset -> ~/dev; set-but-empty -> nothing.
	got, err := EnvMap(map[string]string{"HOME": "/h", "FLEET_SCAN_ROOTS": "/a:/b"}).ScanRoots()
	if err != nil || strings.Join(got, ",") != "/a,/b" {
		t.Fatalf("ScanRoots = %v,%v", got, err)
	}
	got, err = EnvMap(map[string]string{"HOME": "/h"}).ScanRoots()
	if err != nil || len(got) != 1 || got[0] != "/h/dev" {
		t.Fatalf("ScanRoots default = %v,%v", got, err)
	}
	got, err = EnvMap(map[string]string{"HOME": "/h", "FLEET_SCAN_ROOTS": ""}).ScanRoots()
	if err != nil || len(got) != 1 || got[0] != "/h/dev" {
		t.Fatalf("ScanRoots empty-set = %v,%v want [/h/dev] (if raw is falsy)", got, err)
	}
	// ~ expands per root (home.py:1426).
	got, err = EnvMap(map[string]string{"HOME": "/h", "FLEET_SCAN_ROOTS": "~/x"}).ScanRoots()
	if err != nil || len(got) != 1 || got[0] != "/h/x" {
		t.Fatalf("ScanRoots tilde = %v,%v", got, err)
	}
}

func TestSurfaceOriginArms(t *testing.T) {
	// home.py:972-988 _surface_origin. envName "CHAT_DIR" uses the
	// ChatSurfaceName ("chat") under a redirected root.
	t.Run("explicit wins", func(t *testing.T) {
		r := EnvMap(map[string]string{
			"FLEET_CHAT_DIR": "/explicit", "FLEET_HOME": "/sandbox", "HOME": "/h"})
		p, arm, err := r.SurfaceOrigin("CHAT_DIR", ChatSurfaceName, ChatDefaultDir, false)
		if err != nil || p != "/explicit" || arm != ArmExplicit {
			t.Fatalf("SurfaceOrigin = %q,%q,%v", p, arm, err)
		}
	})
	t.Run("redirected home pulls chat under root", func(t *testing.T) {
		r := EnvMap(map[string]string{"FLEET_HOME": "/sandbox", "HOME": "/h"})
		p, err := r.ChatDir()
		if err != nil || p != "/sandbox/chat" {
			t.Fatalf("ChatDir = %q,%v want /sandbox/chat", p, err)
		}
		p2, arm2, err := r.SurfaceOrigin("CHAT_DIR", ChatSurfaceName, ChatDefaultDir, false)
		if err != nil || p2 != "/sandbox/chat" || arm2 != ArmRedirected {
			t.Fatalf("SurfaceOrigin = %q,%q,%v", p2, arm2, err)
		}
	})
	t.Run("HOME redirected off passwd home is REDIRECTED even at default root", func(t *testing.T) {
		// home.py:981 set comparison: default_home (/h/.fleet) and
		// account_home (<passwd home>/.fleet) realpath DIFFER, so the
		// right side has two elements and {root} can never equal it —
		// the surface is REDIRECTED even though fleet_home ==
		// default_home. This is the "HOME=<tmp> alone" sandbox clause.
		sandbox := t.TempDir()
		r := EnvMap(map[string]string{"HOME": sandbox})
		p, arm, err := r.SurfaceOrigin("CHAT_DIR", ChatSurfaceName, ChatDefaultDir, false)
		if err != nil {
			t.Fatal(err)
		}
		if arm != ArmRedirected {
			t.Fatalf("arm = %q want REDIRECTED", arm)
		}
		if p != join(sandbox, ".fleet", "chat") {
			t.Fatalf("path = %q want %q", p, join(sandbox, ".fleet", "chat"))
		}
	})
	t.Run("default arm on live root", func(t *testing.T) {
		// DEFAULT requires all three realpaths equal: fleet_home ==
		// default_home == account_home, i.e. HOME must BE the passwd
		// home. Inject it from the account database itself.
		if _, err := os.Stat("/dev/shm"); err != nil {
			t.Skip("no /dev/shm on this host")
		}
		u, err := user.Current()
		if err != nil || u.HomeDir == "" {
			t.Skip("no account database entry")
		}
		r := EnvMap(map[string]string{"HOME": u.HomeDir})
		p, arm, err := r.SurfaceOrigin("CHAT_DIR", ChatSurfaceName, ChatDefaultDir, false)
		if err != nil || p != ChatDefaultDir || arm != ArmDefault {
			t.Fatalf("SurfaceOrigin = %q,%q,%v want %q,DEFAULT", p, arm, err, ChatDefaultDir)
		}
	})
}

func TestNormpathParity(t *testing.T) {
	// posixpath.normpath ground truth, measured against CPython — the
	// shapes abspath/realpath depend on. Note: NO trailing-slash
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

func TestRealpathResolvesSymlinks(t *testing.T) {
	tmp := t.TempDir()
	if err := os.MkdirAll(filepath.Join(tmp, "real", "sub"), 0o755); err != nil {
		t.Fatal(err)
	}
	link := filepath.Join(tmp, "link")
	if err := os.Symlink(filepath.Join(tmp, "real"), link); err != nil {
		t.Fatal(err)
	}
	// /tmp/x/link/sub -> /tmp/x/real/sub; the ".." arm pops the RESOLVED
	// parent (realpath's whole point vs lexical normpath).
	got, err := realpath(filepath.Join(link, "sub", ".."))
	if err != nil {
		t.Fatal(err)
	}
	want, _ := filepath.EvalSymlinks(filepath.Join(tmp, "real"))
	if got != want {
		t.Fatalf("realpath = %q want %q", got, want)
	}
	// A missing tail never fails (strict=False).
	got, err = realpath(filepath.Join(link, "no-such-tail"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasSuffix(got, "real/no-such-tail") {
		t.Fatalf("realpath missing tail = %q", got)
	}
	// A symlink LOOP terminates: posixpath.realpath(strict=False) leaves
	// the revisit literal rather than raising or hanging.
	if err := os.Symlink("b", filepath.Join(tmp, "a")); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("a", filepath.Join(tmp, "b")); err != nil {
		t.Fatal(err)
	}
	got, err = realpath(filepath.Join(tmp, "a"))
	if err != nil {
		t.Fatal(err)
	}
	if !strings.HasSuffix(got, "/a") {
		t.Fatalf("realpath loop = %q, want literal /a tail", got)
	}
}

func TestCliNames(t *testing.T) {
	// home.py:192 CLI_NAMES = COMMAND_COMPAT + COMMAND_LIVE = ("fab","fleet").
	got := CliNames()
	if strings.Join(got, ",") != "fab,fleet" {
		t.Fatalf("CliNames = %v", got)
	}
}

func TestClaudeSlug(t *testing.T) {
	// re.sub(r"[^A-Za-z0-9-]", "-", s) per CHARACTER: one multi-byte
	// rune becomes ONE "-", never one per byte.
	cases := []struct{ in, want string }{
		{"abc-XYZ_019", "abc-XYZ-019"}, // "_" is outside the class
		{"/a/b", "-a-b"},               // "/" -> "-" (replace and sub agree)
		{"a//b", "a--b"},               // each slash its own "-"
		{"héllo", "h-llo"},             // é is ONE rune -> ONE "-"
		{"a b\tc", "a-b-c"},
		{"", ""},
	}
	for _, tc := range cases {
		if got := claudeSlug(tc.in); got != tc.want {
			t.Errorf("claudeSlug(%q) = %q want %q", tc.in, got, tc.want)
		}
	}
}

func TestMemoryDirs(t *testing.T) {
	// home.py:1474-1490: slug of expanduser("~") / of the arg, always
	// under ~/.claude/projects/<slug>/memory.
	r := EnvMap(map[string]string{"HOME": "/h"})
	got, err := r.AdoptedMemoryDir()
	if err != nil {
		t.Fatal(err)
	}
	if want := "/h/.claude/projects/-h/memory"; got != want {
		t.Fatalf("AdoptedMemoryDir = %q want %q", got, want)
	}
	got, err = r.ClaudeMemoryDirFor("/p q/r")
	if err != nil {
		t.Fatal(err)
	}
	// "/p q/r" -> "-p-q-r" (slash and space each become "-").
	if want := "/h/.claude/projects/-p-q-r/memory"; got != want {
		t.Fatalf("ClaudeMemoryDirFor = %q want %q", got, want)
	}
}
