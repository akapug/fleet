package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync"
	"testing"
)

const (
	testNew = "1111111111111111111111111111111111111111"
	testOld = "2222222222222222222222222222222222222222"
)

func testTable(writer string) map[string]any {
	return map[string]any{
		"routes": map[string]string{"fleet chat": "old", "fleet chat read": "new", "fleet settings": "old"},
		"domains": map[string]any{"chat": map[string]any{"prefix": "fleet chat", "writer": writer,
			"reads": []string{"fleet chat read"}}},
		"services": map[string]any{"fleetd": map[string]any{"product": "fleet",
			"socket": "fleetd-front/run/fleetd.sock", "timeout_ms": 200}},
	}
}

// movedTable is chat with its writer here, as this tree ships it.
func movedTable() map[string]any {
	table := testTable("new")
	table["routes"] = map[string]string{"fleet chat read": "new", "fleet chat post": "new", "fleet dm": "new",
		"fleet chat wait": "new", "fleet settings": "old"}
	domain := table["domains"].(map[string]any)["chat"].(map[string]any)
	domain["bare"] = "fleet chat read"
	table["not_yet"] = map[string]any{"fleet chat seats": map[string]string{}}
	return table
}

// A release on disk: the built client, and beside it under releases/ a tripwire sibling whose bin/fleet and bin/fab print
// "old <path> <args>" and exit 7. Nothing names the sibling, so no call may reach it (ranTripwire). The script is no
// interpreter's program, so nothing here needs Python.
func plantPair(t *testing.T, client string, table map[string]any) (estate, entry string) {
	t.Helper()
	estate = t.TempDir()
	fresh := filepath.Join(estate, "releases", testNew)
	old := filepath.Join(estate, "releases", testOld)
	for _, dir := range []string{filepath.Join(fresh, "bin"), filepath.Join(fresh, "entry-points"), filepath.Join(old, "bin")} {
		if err := os.MkdirAll(dir, 0o755); err != nil {
			t.Fatal(err)
		}
	}
	raw, err := os.ReadFile(client)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(fresh, "bin", "fleetc"), raw, 0o755); err != nil {
		t.Fatal(err)
	}
	doc, _ := json.Marshal(table)
	if err := os.WriteFile(filepath.Join(fresh, routesFile), doc, 0o644); err != nil {
		t.Fatal(err)
	}
	// The dispatch projection a release carries beside the whole table (scripts/routes-client). A fixture
	// table is already only what the client decodes, so the same bytes serve as its projection.
	if err := os.WriteFile(filepath.Join(fresh, routesProjection), doc, 0o644); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"fleet", "fab"} {
		if err := os.Symlink("../bin/fleetc", filepath.Join(fresh, "entry-points", name)); err != nil {
			t.Fatal(err)
		}
		script := "#!/bin/sh\necho \"old $0 $*\"\necho \"path=$PATH\"\nexit 7\n"
		if err := os.WriteFile(filepath.Join(old, "bin", name), []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	return estate, filepath.Join(fresh, "entry-points", "fleet")
}

// ranTripwire says the planted sibling's script ran: it prints "old <path> <args>" and exits 7. Nothing names it, so no
// call may ever reach it.
func ranTripwire(out string, code int) bool {
	return code == 7 || strings.HasPrefix(out, "old /")
}

// answeredNotYet says the call answered the cut's one line for spelling: last on stderr, exit 2, or for a help ask on
// stdout, exit 0. A legacy spelling's teaching line (commandhelp.Hint) may come before it on stderr, and a folded spelling's
// line carries its successor clause (notYetAnswer).
func answeredNotYet(out, stderr string, code int, spelling string) bool {
	return answeredNotYetWith(out, stderr, code, spelling, "")
}

// answeredNotYetWith is answeredNotYet for a spelling whose `not_yet` row names a successor: the line carries it as the front
// prints it (notYetAnswer), so a row's pointer is read from the shipped table, never assumed absent.
func answeredNotYetWith(out, stderr string, code int, spelling, successor string) bool {
	line := notYetAnswer(spelling, successor) + "\n"
	return code == exitNotYet && strings.HasSuffix(stderr, line) && (stderr == line || strings.HasSuffix(strings.TrimSuffix(stderr, line), "\n")) && out == "" ||
		code == 0 && out == line
}

// builtClient is this package's client, built once for the whole test binary: 31 tests ask for it, and a `go
// build` each (a link at best, a whole compile under a test's own HOME) held the package's tests near 60 s of
// building. Every caller copies or execs it, none writes it. The build runs in the environment the test binary
// started with, never a test's t.Setenv, so its object cache is the caller's warm one.
var builtClient struct {
	once      sync.Once
	dir, path string
	out       []byte
	err       error
}

var startEnv = os.Environ()

var testStateHome string

func TestMain(m *testing.M) {
	var home string
	if existing := os.Getenv("FLEET_TEST_STATE_ROOT"); existing != "" {
		testStateHome = existing
	} else if os.Getenv("FLEETC_HELPER") == "" && os.Getenv("FLEET_TEST_UNIT_CGROUP") == "" && os.Getenv("FLEET_TEST_HANDOFF_FALLBACK") == "" {
		var err error
		home, err = os.MkdirTemp("", "fleetc-test-home-")
		if err != nil {
			panic(err)
		}
		testStateHome = home
		os.Setenv("FLEET_TEST_STATE_ROOT", home)
		os.Setenv("HOME", home)
		os.Setenv("FLEET_HOME", filepath.Join(home, ".fleet"))
		os.Unsetenv("FAB_HOME")
		os.Unsetenv("MELD_HOME")
		os.Unsetenv("FLEETD_SOCK")
		os.Unsetenv("FLEETD_KEY_FILE")
	}
	code := m.Run()
	if builtClient.dir != "" {
		os.RemoveAll(builtClient.dir)
	}
	if home != "" {
		os.RemoveAll(home)
	}
	os.Exit(code)
}

func buildClient(t *testing.T) string {
	t.Helper()
	if prebuilt := os.Getenv("FLEET_TEST_CLIENT_BIN"); prebuilt != "" {
		return prebuilt
	}
	builtClient.once.Do(func() {
		builtClient.dir, builtClient.err = os.MkdirTemp("", "fleetc-test-")
		if builtClient.err != nil {
			return
		}
		builtClient.path = filepath.Join(builtClient.dir, "fleetc")
		build := exec.Command("go", "build", "-o", builtClient.path, ".")
		build.Env = startEnv
		builtClient.out, builtClient.err = build.CombinedOutput()
	})
	if builtClient.err != nil {
		t.Fatalf("go build: %v\n%s", builtClient.err, builtClient.out)
	}
	return builtClient.path
}

func runEntry(t *testing.T, home, entry string, env []string, args ...string) (stdout, stderr string, code int) {
	t.Helper()
	stdout, stderr, code, err := entryRun(home, entry, env, args...)
	if err != nil {
		t.Fatal(err)
	}
	return stdout, stderr, code
}

// entryRun is runEntry for a goroutine of its own, where t.Fatal may not be called: an exec failure comes back as err.
func entryRun(home, entry string, env []string, args ...string) (stdout, stderr string, code int, err error) {
	cmd := exec.Command(entry, args...)
	// No python on this PATH, and no key: a routed verb here reaches nothing by accident.
	cmd.Env = append([]string{"PATH=/nonexistent", "FLEET_HOME=" + home}, env...)
	var out, errb strings.Builder
	cmd.Stdout, cmd.Stderr = &out, &errb
	err = cmd.Run()
	if exit, ok := err.(*exec.ExitError); ok {
		return out.String(), errb.String(), exit.ExitCode(), nil
	}
	return out.String(), errb.String(), 0, err
}

// writeSeatKey is the keysig vector for seed bytes 0..63, in a file of its own.
func writeSeatKey(t *testing.T) string {
	t.Helper()
	path := filepath.Join(t.TempDir(), "seat.json")
	doc := `{"seed_hex":"000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f` +
		`202122232425262728292a2b2c2d2e2f303132333435363738393a3b3c3d3e3f",` +
		`"public_key_hex":"335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a"}`
	if err := os.WriteFile(path, []byte(doc), 0o600); err != nil {
		t.Fatal(err)
	}
	return path
}
