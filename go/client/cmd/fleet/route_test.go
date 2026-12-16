package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"sync"
	"testing"

	"github.com/akapug/fleet/client/internal/envhome"
)

const (
	testNew = "1111111111111111111111111111111111111111"
	testOld = "2222222222222222222222222222222222222222"
)

func TestHistoricalTransportFailureNeverFallsBack(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FLEETD_KEY_FILE", filepath.Join(home, "absent-key.json"))
	for _, verb := range []string{"elder", "ship"} {
		outcome := serveHistorical(verb)([]string{"--apply"}, routeCall{socket: filepath.Join(home, "absent.sock")})
		if !outcome.served || outcome.exit != 2 || outcome.miss != nil {
			t.Fatalf("%s could fall back after an unknown outcome: %#v", verb, outcome)
		}
	}
}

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
	// The dispatch projection a release carries beside the whole table (scripts/routeclient.py). A fixture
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

// builtClient is this package's client, built once for the whole test binary: 31 tests ask for it, and a `go build` each
// (a link at best, a whole compile under a test's own HOME) held the package's tests near 60 s of building (11-12). Every
// caller copies or execs it, none writes it. The build runs in the environment the test binary started with, never a
// test's t.Setenv, so its object cache is the caller's warm one.
var builtClient struct {
	once      sync.Once
	dir, path string
	out       []byte
	err       error
}

var startEnv = os.Environ()

func TestMain(m *testing.M) {
	code := m.Run()
	if builtClient.dir != "" {
		os.RemoveAll(builtClient.dir)
	}
	os.Exit(code)
}

func buildClient(t *testing.T) string {
	t.Helper()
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

func TestMatchRouteIsTheLongestLeadingWords(t *testing.T) {
	raw, _ := json.Marshal(testTable("new"))
	var table routeTable
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	table.NotYet = map[string]notYetRow{"fleet chat react": {}}
	for _, c := range []struct {
		args        []string
		verb, route string
	}{
		{[]string{"chat", "read", "--room", "x"}, "fleet chat read", routeNew},
		{[]string{"chat", "post"}, "fleet chat", routeNotYet}, // a row reading anything but new is not yet
		{[]string{"chat", "--read", "read"}, "fleet chat", routeNotYet},
		{[]string{"chat", "react", "x"}, "fleet chat react", routeNotYet},
		{[]string{"settings", "get", "k"}, "fleet settings", routeNotYet},
		{[]string{"--version"}, "", routeNone},
		{[]string{"nothing", "here"}, "", routeNone},
	} {
		verb, route := table.route("fleet", c.args)
		if verb != c.verb || route != c.route {
			t.Errorf("%v -> %q %q, want %q %q", c.args, verb, route, c.verb, c.route)
		}
	}
}

func TestDomainOfNamesTheWriter(t *testing.T) {
	raw, _ := json.Marshal(testTable("new"))
	var table routeTable
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	if name, d := table.domainOf("fleet", []string{"chat", "post"}); name != "chat" || d.Writer != "new" {
		t.Errorf("chat post -> %q %q", name, d.Writer)
	}
	if name, _ := table.domainOf("fleet", []string{"settings"}); name != "" {
		t.Errorf("settings -> domain %q", name)
	}
}

// The shipped table, read by this client: `fleet cmd` is served (fleetd/sessions/verbs.py cmd_verb, routeHandlers'
// serveCLI("cmd")), so a stale not_yet row for it would make underNotYet suppress the auto-route and the door would
// answer not-yet for a verb that is built. `fleet chat help` is answered by the client before the table is read, so it
// needs no row at all.
func TestTheShippedTableServesFleetCmdAndChatHelp(t *testing.T) {
	rt := shippedTable(t)
	if _, later := rt.NotYet["fleet cmd"]; later {
		t.Error("routes.json still carries a not_yet row for fleet cmd: underNotYet would suppress its auto-route")
	}
	if _, later := rt.NotYet["fleet chat help"]; later {
		t.Error("routes.json still carries a not_yet row for fleet chat help: the client answers it before the table")
	}
	// readRoutes is where the auto-route runs: a handler this client serves and the table names nowhere routes here,
	// unless a not_yet spelling covers it.
	cwd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	read, err := readRoutes(filepath.Clean(filepath.Join(cwd, "../../..")))
	if err != nil {
		t.Fatal(err)
	}
	if _, later := read.NotYet["fleet cmd"]; later {
		t.Fatal("readRoutes kept a not_yet row for fleet cmd: the check below would pass for the wrong reason")
	}
	if verb, route := read.route("fleet", []string{"cmd", "sid-1"}); verb != "fleet cmd" || route != routeNew {
		t.Fatalf("fleet cmd -> %q %q, want fleet cmd new", verb, route)
	}
	if door := read.door("fleet", "fleet cmd", routeNew, []string{"cmd", "sid-1"}); door != doorServe {
		t.Fatalf("fleet cmd door -> %q, want %q", door, doorServe)
	}
}

// The shipped table, read by this client: the mood port serves every check-in flag gen 1 served, so a plain check-in, a
// flagged one and `fleet seat mood rank` all route here and no spelling of the domain is not-yet.
func TestTheShippedMoodTableKeepsNothingNotYet(t *testing.T) {
	rt := shippedTable(t)
	if verb, route := rt.route("fleet", []string{"seat", "mood", "set", "happy"}); verb != "fleet seat mood set" || route != routeNew {
		t.Fatalf("plain check-in -> %q %q", verb, route)
	}
	if verb, route := rt.route("fleet", []string{"seat", "mood", "rank"}); verb != "fleet seat mood" || route != routeNew {
		t.Fatalf("mood rank -> %q %q", verb, route)
	}
	for _, args := range [][]string{{"seat", "mood", "set", "stuck", "--blocker", "x"}, {"seat", "mood", "set", "stuck", "--lane=x"},
		{"seat", "mood", "set", "ok", "--axis", "hooks=5", "--evidence", "hooks=x"}, {"seat", "mood"}} {
		name, d := rt.domainOf("fleet", args)
		if name != "mood" || d.Writer != writerNew || rt.notYetSpelling("fleet", args) {
			t.Errorf("%v -> domain %q writer %q not-yet %v", args, name, d.Writer, rt.notYetSpelling("fleet", args))
		}
	}
}

// The owner's verbs: a fab word whose record the fleet service holds goes to the fleet socket, not fabd.
func TestOwnerVerbsGoToTheFleetSocket(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"] = map[string]string{"fleet decide": "new", "fab goal": "new", "fleet asks": "new"}
	table["domains"] = map[string]any{"goal": map[string]any{"prefix": "fab goal", "writer": "new"}}
	_, entry := plantPair(t, client, table)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	for _, run := range []struct {
		entry string
		args  []string
	}{{entry, []string{"decide", "list"}}, {fab, []string{"goal", "list"}}, {entry, []string{"asks"}}} {
		out, stderr, code := runEntry(t, t.TempDir(), run.entry, nil, run.args...)
		if code != 2 || ranTripwire(out, code) || stderr == "" || strings.Contains(stderr, fabcBinary) {
			t.Errorf("%v: code %d out %q stderr %q", run.args, code, out, stderr)
		}
	}
	var loaded routeTable
	doc, _ := json.Marshal(table)
	if err := json.Unmarshal(doc, &loaded); err != nil {
		t.Fatal(err)
	}
	if bad := loaded.unserved(t.TempDir()); len(bad) != 0 {
		t.Errorf("the door would refuse: %v", bad)
	}
}

func TestFleetVersionWorksOffline(t *testing.T) {
	entry := filepath.Join(t.TempDir(), "fleet")
	if err := os.Link(buildClient(t), entry); err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile("../../../routes.json")
	if err != nil {
		t.Fatal(err)
	}
	var release struct{ Version string }
	if err := json.Unmarshal(raw, &release); err != nil || release.Version == "" {
		t.Fatalf("missing product version in routes.json: %v", err)
	}
	for _, arg := range []string{"--version", "version"} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, arg)
		if code != 0 || stderr != "" || out != "fleet "+release.Version+"\n" {
			t.Errorf("%s: code %d out %q stderr %q", arg, code, out, stderr)
		}
	}
}

func TestReleaseBuiltBinary(t *testing.T) {
	client := buildClient(t)

	t.Run("a not-yet verb answers one line by name, exit 2, and runs nothing", func(t *testing.T) {
		_, entry := plantPair(t, client, testTable("new"))
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "settings", "get", "k")
		if !answeredNotYet(out, stderr, code, "fleet settings") {
			t.Fatalf("code %d out %q stderr %q", code, out, stderr)
		}
	})

	t.Run("a routed read with no key or no fleetd refuses, and never falls back", func(t *testing.T) {
		_, entry := plantPair(t, client, testTable("new"))
		for _, env := range [][]string{nil, {"FLEET_CHAT_NAME=s1"}} {
			for _, args := range [][]string{{"chat", "read", "--room", "r"}, {"chat", "read"},
				{"chat", "read", "--room", "r", "--follow"}, {"chat", "read", "--room", "r", "--deliver"}} {
				out, stderr, code := runEntry(t, t.TempDir(), entry, env, args...)
				if code != 2 || ranTripwire(out, code) || stderr == "" {
					t.Errorf("%v %v: code %d out %q stderr %q", env, args, code, out, stderr)
				}
			}
		}
	})

	t.Run("an uninstalled piece's verb answers so and names its restore; the rest still routes", func(t *testing.T) {
		_, entry := plantPair(t, client, testTable("new"))
		home := t.TempDir()
		dir := filepath.Join(home, "_global", "pieces")
		if err := os.MkdirAll(dir, 0o700); err != nil {
			t.Fatal(err)
		}
		// The record names pieces only; their verbs come from the release's own table (an old record's routes are ignored).
		release := filepath.Dir(filepath.Dir(entry))
		table := `{"pieces": {"chat": {"routes": ["fleet chat"]}, "planner": {"routes": ["fleet plan"]}, "fleetd": {"routes": ["fleet pieces"]}}}`
		if err := os.MkdirAll(filepath.Join(release, "fleetd"), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(release, piecesTable), []byte(table), 0o644); err != nil {
			t.Fatal(err)
		}
		off := `{"chat": {"run": "chat-20261106T000000Z-ab12"}, "planner": {"run": "p-1", "routes": ["fleet settings"]}}`
		if err := os.WriteFile(filepath.Join(dir, "off.json"), []byte(off), 0o600); err != nil {
			t.Fatal(err)
		}
		out, stderr, code := runEntry(t, home, entry, nil, "chat", "read", "--room", "r")
		if code != 1 || ranTripwire(out, code) || !strings.Contains(stderr, "piece chat, uninstalled") ||
			!strings.Contains(stderr, "fleet pieces restore chat-20261106T000000Z-ab12 --apply") {
			t.Fatalf("code %d out %q stderr %q", code, out, stderr)
		}
		// A table that won't read is said and serves as installed: the read then refuses for want of a key.
		if err := os.WriteFile(filepath.Join(release, piecesTable), []byte("{not json"), 0o644); err != nil {
			t.Fatal(err)
		}
		out, stderr, code = runEntry(t, home, entry, nil, "chat", "read", "--room", "r")
		if code != 2 || ranTripwire(out, code) || !strings.Contains(stderr, piecesTable+" does not read") {
			t.Fatalf("an unreadable table: code %d out %q stderr %q", code, out, stderr)
		}
		if err := os.WriteFile(filepath.Join(release, piecesTable), []byte(table), 0o644); err != nil {
			t.Fatal(err)
		}
		out, stderr, code = runEntry(t, home, entry, nil, "settings", "get", "k")
		if !answeredNotYet(out, stderr, code, "fleet settings") {
			t.Fatalf("an installed verb: code %d out %q stderr %q", code, out, stderr)
		}
		if err := os.WriteFile(filepath.Join(dir, "off.json"), []byte("{not json"), 0o600); err != nil {
			t.Fatal(err)
		}
		out, stderr, code = runEntry(t, home, entry, nil, "chat", "read", "--room", "r")
		if code != 2 || ranTripwire(out, code) || !strings.Contains(stderr, "does not read") {
			t.Fatalf("an unreadable record: code %d out %q stderr %q", code, out, stderr)
		}
		// A record the front cannot open (here a folder in its place) is said too, not passed over in silence.
		other := t.TempDir()
		if err := os.MkdirAll(filepath.Join(other, "_global", "pieces", "off.json"), 0o700); err != nil {
			t.Fatal(err)
		}
		out, stderr, code = runEntry(t, other, entry, nil, "chat", "read", "--room", "r")
		if code != 2 || ranTripwire(out, code) || !strings.Contains(stderr, "does not read") {
			t.Fatalf("a record that won't open: code %d out %q stderr %q", code, out, stderr)
		}
	})

	t.Run("a served verb never falls back", func(t *testing.T) {
		_, entry := plantPair(t, client, movedTable())
		for _, args := range [][]string{{"chat", "read", "--room", "r"}, {"chat", "post", "hello"}} {
			out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
			if code != 2 || ranTripwire(out, code) || stderr == "" {
				t.Errorf("%v: code %d out %q stderr %q", args, code, out, stderr)
			}
		}
	})

	t.Run("a served verb dials the table's socket", func(t *testing.T) {
		home, err := os.MkdirTemp("", "rt")
		if err != nil {
			t.Fatal(err)
		}
		t.Cleanup(func() { os.RemoveAll(home) })
		// An application refusal proves the dial without making the writer retry a disconnected peer.
		_, stop := fakeFleetd(t, filepath.Join(home, "_global", "fleetd-front"), "okfalse")
		defer stop()
		_, entry := plantPair(t, client, movedTable())
		key := writeSeatKey(t)
		_, stderr, code := runEntry(t, home, entry, []string{"FLEETD_KEY_FILE=" + key}, "chat", "post", "--room", "r", "text")
		if code != 2 || !strings.Contains(stderr, "hook_unavailable") {
			t.Fatalf("the front's socket did not answer: code %d stderr %q", code, stderr)
		}
	})

	t.Run("a bare prefix means the verb the table says", func(t *testing.T) {
		_, entry := plantPair(t, client, movedTable())
		// Bare `fleet chat` is a short usage, not a read of room main (naive-agent 8:15am confusion 2).
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "chat")
		if code != 0 || !strings.Contains(out, "usage: fleet chat") || stderr != "" {
			t.Errorf("bare chat: code %d out %q stderr %q", code, out, stderr)
		}
		for _, args := range [][]string{{"chat", "--room", "r"}} {
			out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
			if code != 2 || ranTripwire(out, code) || !strings.Contains(stderr, "no seat key") {
				t.Errorf("%v: code %d out %q stderr %q", args, code, out, stderr)
			}
		}
	})

	t.Run("a not-yet spelling under a served domain answers so; an unknown one is diagnosed", func(t *testing.T) {
		_, entry := plantPair(t, client, movedTable())
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "chat", "seats", "--all")
		if !answeredNotYet(out, stderr, code, "fleet chat seats") {
			t.Fatalf("code %d out %q stderr %q", code, out, stderr)
		}
		out, stderr, code = runEntry(t, t.TempDir(), entry, nil, "chat", "react", "x")
		if code != 3 || ranTripwire(out, code) || !strings.Contains(stderr, "unknown command") {
			t.Fatalf("code %d out %q stderr %q", code, out, stderr)
		}
		out, stderr, code = runEntry(t, t.TempDir(), entry, nil, "chat", "seats", "--help")
		if !answeredNotYet(out, stderr, code, "fleet chat seats") {
			t.Fatalf("help: code %d out %q stderr %q", code, out, stderr)
		}
		out, stderr, code = runEntry(t, t.TempDir(), entry, nil, "chat", "post", "--help")
		if code != 0 || !strings.Contains(out, "usage: fleet chat post") || stderr != "" {
			t.Fatalf("a served verb: code %d out %q stderr %q", code, out, stderr)
		}
	})

	t.Run("a release seal naming an old release changes nothing", func(t *testing.T) {
		estate, entry := plantPair(t, client, testTable("new"))
		seal := []byte(`{"old_release":"` + testOld + `"}`)
		if err := os.WriteFile(filepath.Join(estate, "releases", testNew, "artifact-manifest.json"), seal, 0o644); err != nil {
			t.Fatal(err)
		}
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "settings")
		if !answeredNotYet(out, stderr, code, "fleet settings") {
			t.Fatalf("sealed: code %d out %q stderr %q", code, out, stderr)
		}
	})

	t.Run("a verb this client serves that the table names nowhere runs here; a typo is named one", func(t *testing.T) {
		table := testTable("new")
		table["routes"] = map[string]string{"fleet chat read": "new"}
		table["not_yet"] = map[string]any{"fleet hooks": map[string]string{}}
		_, entry := plantPair(t, client, table)
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "settings")
		if code == 7 || ranTripwire(out, code) || strings.Contains(stderr, "not in fleet 0.1 yet") {
			t.Fatalf("settings: code %d out %q stderr %q", code, out, stderr)
		}
		// A not-yet row wins over a compiled handler: the table is the answer.
		if out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "hooks"); !answeredNotYet(out, stderr, code, "fleet hooks") {
			t.Fatalf("not yet: code %d out %q stderr %q", code, out, stderr)
		}
		_, stderr, code = runEntry(t, t.TempDir(), entry, nil, "ssetings")
		if code != 3 || !strings.Contains(stderr, "unknown command") {
			t.Fatalf("typo: code %d stderr %q", code, stderr)
		}
	})

	// naive r12: routes.json has no bare `fleet store` row, so `fleet store --help` met the unknown-command refusal (exit 3)
	// before the group listing ever ran. The whole front, not only groupHelpFor: help of a routeless group lists, exit 0.
	t.Run("help of a group with no route row of its own lists its served verbs", func(t *testing.T) {
		table := testTable("new")
		table["routes"].(map[string]string)["fleet store list"] = "new"
		table["routes"].(map[string]string)["fleet store get"] = "new"
		_, entry := plantPair(t, client, table)
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "store", "--help")
		if code != 0 || !strings.Contains(out, "usage: fleet store VERB [args]\n") || !strings.Contains(out, "\n  fleet store list\n") {
			t.Fatalf("store --help: code %d out %q stderr %q", code, out, stderr)
		}
		_, stderr, code = runEntry(t, t.TempDir(), entry, nil, "stor", "--help")
		if code != 3 || !strings.Contains(stderr, "unknown command") {
			t.Fatalf("a routeless typo asked for help: code %d stderr %q", code, stderr)
		}
	})

	t.Run("a seats/ link naming another release is no pin: the table decides", func(t *testing.T) {
		estate, entry := plantPair(t, client, testTable("new"))
		seats := filepath.Join(estate, "seats")
		if err := os.MkdirAll(seats, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink(filepath.Join("..", "releases", testOld), filepath.Join(seats, "s1")); err != nil {
			t.Fatal(err)
		}
		out, stderr, code := runEntry(t, t.TempDir(), entry, []string{"FLEET_CHAT_NAME=s1"}, "chat", "read", "--room", "r")
		if code != 2 || ranTripwire(out, code) || stderr == "" {
			t.Fatalf("code %d out %q stderr %q", code, out, stderr)
		}
	})

	t.Run("a front pin outside the estate refuses", func(t *testing.T) {
		estate, entry := plantPair(t, client, testTable("new"))
		seats := filepath.Join(estate, "front-seats")
		if err := os.MkdirAll(seats, 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.Symlink("/bin", filepath.Join(seats, "s1")); err != nil {
			t.Fatal(err)
		}
		_, stderr, code := runEntry(t, t.TempDir(), entry, []string{"FLEET_CHAT_NAME=s1"}, "settings")
		if code != exit126 || !strings.Contains(stderr, "outside the estate") {
			t.Fatalf("code %d stderr %q", code, stderr)
		}
	})

	t.Run("routes check names a verb this client cannot serve, and a row that is not new", func(t *testing.T) {
		table := testTable("new")
		table["routes"].(map[string]string)["fleet chat react"] = "new"
		estate, _ := plantPair(t, client, table)
		fleetc := filepath.Join(estate, "releases", testNew, "bin", "fleetc")
		out, err := exec.Command(fleetc, "routes", "check").CombinedOutput()
		if err == nil || !strings.Contains(string(out), "fleet chat react") || !strings.Contains(string(out), "fleet settings (routes \"old\"") {
			t.Fatalf("err %v out %q", err, out)
		}
	})

	t.Run("routes which and notyet say what the table says", func(t *testing.T) {
		table := testTable("new")
		table["routes"] = map[string]string{"fleet chat read": "new"}
		table["not_yet"] = map[string]any{"fleet settings": map[string]string{"owner": "lane x"}}
		estate, _ := plantPair(t, client, table)
		fleetc := filepath.Join(estate, "releases", testNew, "bin", "fleetc")
		raw, err := exec.Command(fleetc, "routes", "which", "fleet", "chat", "read", "--room", "r").Output()
		if err != nil {
			t.Fatal(err)
		}
		var said map[string]string
		if err := json.Unmarshal(raw, &said); err != nil {
			t.Fatal(err)
		}
		if said["route"] != routeNew || said["service"] == "" {
			t.Fatalf("%v", said)
		}
		raw, err = exec.Command(fleetc, "routes", "which", "fleet", "settings", "get").Output()
		if err != nil {
			t.Fatal(err)
		}
		said = nil
		if err := json.Unmarshal(raw, &said); err != nil {
			t.Fatal(err)
		}
		if said["route"] != routeNotYet || said["answer"] != "fleet settings: not in fleet 0.1 yet" || said["owner"] != "lane x" {
			t.Fatalf("%v", said)
		}
		raw, err = exec.Command(fleetc, "routes", "notyet").Output()
		if err != nil || string(raw) != "fleet settings\tlane x\n1 spellings not in fleet 0.1 yet\n" {
			t.Fatalf("notyet: %v %q", err, raw)
		}
		// The same list where a user types it: `fleet routes notyet`, through the release's front.
		raw, err = exec.Command(filepath.Join(estate, "releases", testNew, "entry-points", "fleet"), "routes", "notyet").Output()
		if err != nil || string(raw) != "fleet settings\tlane x\n1 spellings not in fleet 0.1 yet\n" {
			t.Fatalf("fleet routes notyet: %v %q", err, raw)
		}
	})
}

// A not_yet row's `why` is prose the dispatch projection sheds (scripts/routeclient.py DROPPED_ROW_KEYS, 11-15:
// chat-pending read 73,618 B against its 62,662 ceiling). The one verb whose answer IS that prose still prints it:
// `routes notyet --json` reads the release's whole table (readWholeRoutes). The projection must stay small, and this
// call must stay whole -- a payload made small by dropping a field a caller needs is not a cure.
func TestRoutesNotYetJSONStillPrintsWhyTheProjectionSheds(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"] = map[string]string{"fleet chat read": "new"}
	table["not_yet"] = map[string]any{"fleet settings": map[string]any{
		"owner": "lane x", "why": "the settings surface is gen 1's", "successor": "no known successor",
		"provenance": "journal/example.json"}}
	estate, _ := plantPair(t, client, table)
	// The release the door stages: the whole table beside its dispatch projection, which lacks the prose fields.
	release := filepath.Join(estate, "releases", testNew)
	projection := map[string]any{}
	for key, value := range table {
		projection[key] = value
	}
	projection["not_yet"] = map[string]any{"fleet settings": map[string]any{
		"owner": "lane x", "successor": "no known successor"}}
	doc, _ := json.Marshal(projection)
	if err := os.WriteFile(filepath.Join(release, routesProjection), doc, 0o644); err != nil {
		t.Fatal(err)
	}
	fleetc := filepath.Join(release, "bin", "fleetc")
	raw, err := exec.Command(fleetc, "routes", "notyet", "--json").Output()
	if err != nil {
		t.Fatalf("routes notyet --json: %v %q", err, raw)
	}
	var rows map[string]map[string]string
	if err := json.Unmarshal(raw, &rows); err != nil {
		t.Fatal(err)
	}
	if got := rows["fleet settings"]["why"]; got != "the settings surface is gen 1's" {
		t.Fatalf("notyet --json printed why %q, want the whole table's: the call must read routes.json, not the "+
			"projection that sheds it: %s", got, raw)
	}
	// The dispatch answer is unchanged: the projection still names the spelling and its successor.
	raw, err = exec.Command(fleetc, "routes", "which", "fleet", "settings", "get").Output()
	if err != nil {
		t.Fatalf("routes which: %v %q", err, raw)
	}
	var said map[string]string
	if err := json.Unmarshal(raw, &said); err != nil {
		t.Fatal(err)
	}
	if said["route"] != routeNotYet || said["owner"] != "lane x" {
		t.Fatalf("dispatch by the projection lost the row: %v", said)
	}
}

// An alias row is the other program's spelling of one verb (naive r7 task 11: `fleet task show 1` was an unknown command while
// `fab task show` served it). Served here, the alias runs as its target with the caller's words; with its target still old, the
// alias keeps its own argv for the old release, whose fleet forwards to fab; and help on it is the target's local help.
func TestNestedFabRoutesPreserveAllSubcommandWords(t *testing.T) {
	client := buildClient(t)
	doc := testTable("old")
	doc["routes"] = map[string]string{"fab maint": "new", "fab maint ask": "new", "fab maint share": "new", "fab maint deny": "new", "fab maint sync": "new"}
	estate, entry := plantPair(t, client, doc)
	entry = filepath.Join(filepath.Dir(entry), "fab")
	if err := os.WriteFile(filepath.Join(estate, "releases", testNew, fabcBinary), []byte("#!/bin/sh\nprintf '%s\\n' \"$*\"\nexit 5\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{{"maint", "ask", "local"}, {"maint", "share", "local", "peer", "1"}, {"maint", "deny", "local", "peer"}, {"maint", "sync", "local"}} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, []string{"FABD_CLIENT_ROOT=" + t.TempDir()}, args...)
		if code != 5 || out != strings.Join(args, " ")+"\n" || stderr != "" {
			t.Errorf("%v: code %d out %q stderr %q", args, code, out, stderr)
		}
	}
}

func TestAnAliasRunsAsItsServedTarget(t *testing.T) {
	client := buildClient(t)
	table := func(route string) map[string]any {
		doc := testTable("old")
		doc["routes"] = map[string]string{"fab task": route, "fleet settings": "old"}
		doc["aliases"] = map[string][]string{"fleet task": {"fab", "task"}, "fleet eval": {"lab", "eval"}}
		return doc
	}
	plantFabc := func(estate string) {
		script := "#!/bin/sh\necho \"fabc $*\"\nexit 5\n"
		if err := os.WriteFile(filepath.Join(estate, "releases", testNew, fabcBinary), []byte(script), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	estate, entry := plantPair(t, client, table("new"))
	plantFabc(estate)
	// A fab verb this release serves goes to fabc only where the caller has a fabd, as the try copy's wrappers give one.
	fabdBound := []string{"FABD_CLIENT_ROOT=" + t.TempDir()}
	for _, args := range [][]string{{"task", "show", "7"}, {"task", "handoff", "task/1", "peer", "--because", "x"}, {"task", "--help"}} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, fabdBound, args...)
		if code != 5 || out != "fabc "+strings.Join(args, " ")+"\n" || stderr != "" {
			t.Errorf("served alias %v: code %d out %q stderr %q", args, code, out, stderr)
		}
	}
	estate, entry = plantPair(t, client, table("old"))
	plantFabc(estate)
	out, _, code := runEntry(t, t.TempDir(), entry, nil, "task", "show", "7")
	if ranTripwire(out, code) || code == 0 {
		t.Errorf("an alias on a not-yet target: code %d out %q", code, out)
	}
	out, _, code = runEntry(t, t.TempDir(), entry, nil, "task", "--help")
	if code != 5 || out != "fabc task --help\n" {
		t.Errorf("help on an alias is its target's local help: code %d out %q", code, out)
	}
}

// The mint's own check (`fleetc routes check`, scripts/deploy.py _smoke_pair) on the table this tree ships: every verb it
// routes new has a way to be served by this client. 11-06: routes.json routed `fab work list` new with no handler, every
// test here passed, and the next mint refused. The control plants that shape and must be named.
func TestTheShippedTableIsServableByThisClient(t *testing.T) {
	release := t.TempDir()
	if err := os.MkdirAll(filepath.Join(release, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, fabcBinary), []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(release, "fabd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, bindHopFile), []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	shipped := shippedTable(t)
	if shipped.Scripts["fleet land"] != "land/lander.py" {
		t.Fatalf("routes.json scripts: fleet land is fleet 0.1's land/lander.py: %v", shipped.Scripts)
	}
	for _, file := range shipped.Scripts {
		if err := os.MkdirAll(filepath.Dir(filepath.Join(release, file)), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(release, file), []byte("#!/bin/sh\n"), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if bad := shipped.unserved(release); len(bad) != 0 {
		t.Fatalf("the mint would refuse routes.json: no way to serve: %v", bad)
	}
	for _, planted := range []string{"fab work zzz", "fab gate zzz", "fab ci zzz", "fab cell zzz", "fleet zzz"} {
		shipped.Routes[planted] = routeNew
		if bad := shipped.unserved(release); !slices.Equal(bad, []string{planted}) {
			t.Errorf("planted %q unserved: %v", planted, bad)
		}
		delete(shipped.Routes, planted)
	}
}

// `routes unbuilt` is the reader's list of routed spellings with no implementation, generated from the same judgement the
// mint refuses on. It exists because a hand-kept not_yet table is what got emptied: PR #7 deletes all 128 rows, and a
// spelling whose route survives (or is added later) with no handler then reads as a working verb. The list must name the
// unbuilt and never the built, catch a route added with no implementation without any table edit, and match the mint.
func TestUnbuiltListsRoutedVerbsWithNoImplementation(t *testing.T) {
	release := t.TempDir()
	if err := os.MkdirAll(filepath.Join(release, "bin"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, fabcBinary), []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(filepath.Join(release, "fabd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, bindHopFile), []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	shipped := shippedTable(t)
	for _, file := range shipped.Scripts {
		if err := os.MkdirAll(filepath.Dir(filepath.Join(release, file)), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(release, file), []byte("#!/bin/sh\n"), 0o755); err != nil {
			t.Fatal(err)
		}
	}

	// DIRECTION 1: the shipped table routes a real implementation, so it is absent from the list.
	if rows := shipped.unbuilt(release); len(rows) != 0 {
		t.Fatalf("the shipped table's built routes appear unbuilt: %v", rows)
	}
	listed := func(rows []unbuiltRow, verb string) bool {
		return slices.ContainsFunc(rows, func(r unbuiltRow) bool { return r.Verb == verb })
	}

	// DIRECTION 2: a route added with no implementation, by a change that edits no table, is IN the list.
	for _, planted := range []string{"fab work zzz", "fab gate zzz", "fab ci zzz", "fab cell zzz", "fleet zzz", "fleet routes unbuilt"} {
		shipped.Routes[planted] = routeNew
		if rows := shipped.unbuilt(release); !listed(rows, planted) {
			t.Errorf("a route with no implementation is not in the unbuilt list: %q %v", planted, rows)
		}
		delete(shipped.Routes, planted)
	}
	// The control for direction 1: a route whose verb IS in routeHandlers is BUILT, so it is absent though routed new, and a
	// verb this client serves by a special-case path outside routeHandlers (`fleet routes`) is not claimed built.
	shipped.Routes["fleet chat read"] = routeNew
	if rows := shipped.unbuilt(release); listed(rows, "fleet chat read") {
		t.Errorf("a route whose verb is in routeHandlers is listed as unbuilt: %v", rows)
	}
	delete(shipped.Routes, "fleet chat read")

	// The list and the mint's refusal read ONE judgement: every unbuilt verb is a refusal, and none is left out either way.
	shipped.Routes["fab work zzz"] = routeNew
	refused := shipped.unserved(release)
	rows := shipped.unbuilt(release)
	if len(rows) != 1 || len(refused) != 1 || rows[0].Verb != "fab work zzz" || !strings.HasPrefix(refused[0], "fab work zzz") {
		t.Fatalf("unbuilt %v and unserved %v disagree on the same table", rows, refused)
	}
}

// Exact children preserve their owner's argv: each goes to the compiled client, gate list/show included (they read the
// receipt ledger there, client/cmd/fabc/gateread.go), never the gate script.
func TestExactNativeFabReadRoutesKeepTheirArgvEvenUnbound(t *testing.T) {
	client := buildClient(t)
	table := shippedTable(t)
	raw, err := json.Marshal(table)
	if err != nil {
		t.Fatal(err)
	}
	var doc map[string]any
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	_, entry := plantPair(t, client, doc)
	release := filepath.Dir(filepath.Dir(entry))
	if err := os.WriteFile(filepath.Join(release, fabcBinary), []byte("#!/bin/sh\nprintf '%s\\n' \"$@\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	// Carry the canonical gate script, so the assertion proves the front passed it over for the compiled client.
	if err := os.MkdirAll(filepath.Join(release, "fabd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, "fabd", "gate.py"), []byte("#!/bin/sh\nprintf 'script\\n'\nprintf '%s\\n' \"$@\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	fab := filepath.Join(filepath.Dir(entry), "fab")
	for _, args := range [][]string{{"gate", "list", "--limit", "1", "--json"}, {"gate", "show", "63a6a4fec70eea92"},
		{"ci", "show", "job-fixture"}, {"cell", "status"}} {
		t.Run(strings.Join(args[:2], " "), func(t *testing.T) {
			want := strings.Join(args, "\n") + "\n"
			out, errout, code := runEntry(t, t.TempDir(), fab, nil, args...)
			if code != 0 || out != want {
				t.Fatalf("argv lost or gen 1 asked: code %d stdout %q stderr %q", code, out, errout)
			}
		})
	}
}

// `fab work list` goes to fleetd's work.list on the release's fleet socket, its selectors whole; with no seat key it refuses,
// and every other `fab work` verb is not yet.
func TestFabWorkListGoesToTheFleetSocket(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"] = map[string]string{"fab work list": "new"}
	table["not_yet"] = map[string]any{"fab work": map[string]string{}}
	table["domains"] = map[string]any{"work": map[string]any{"prefix": "fab work", "writer": "new", "reads": []string{"fab work list"}}}
	estate, entry := plantPair(t, client, table)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	// With no seat key the read is this release's own fab client's, which asks for one (exit 2); a stub stands in for it.
	if err := os.WriteFile(filepath.Join(estate, "releases", testNew, fabcBinary), []byte("#!/bin/sh\necho \"fabc $*: no seat key\" >&2\nexit 2\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	home, err := os.MkdirTemp("", "wl") // short: a unix socket path holds 108 bytes, and t.TempDir's run long
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	_, captured, stop := fakeFleetdAuth(t, filepath.Join(home, "_global", "fleetd-front"))
	defer stop()
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}
	out, stderr, code := runEntry(t, home, fab, key, "work", "list", "--mine")
	_, req := captured.snapshot()
	if req == nil || req["op"] != "work.list" {
		t.Fatalf("fleetd saw %v; code %d out %q stderr %q", req, code, out, stderr)
	}
	if args, _ := req["args"].([]any); len(args) != 1 || args[0] != "--mine" {
		t.Errorf("selectors sent: %v", req["args"])
	}
	if cwd, _ := req["cwd"].(string); !filepath.IsAbs(cwd) {
		t.Errorf("cwd sent: %v", req["cwd"])
	}
	// The fake answers {"echo": true}, which is no read: served, refused, never handed on to the old release.
	if code != 2 || strings.Contains(out, "old ") || !strings.Contains(stderr, "invalid read response") {
		t.Errorf("code %d out %q stderr %q", code, out, stderr)
	}
	for _, args := range [][]string{{"work", "list"}, {"work", "claim", "lane"}} {
		withKey := key
		if args[1] == "list" {
			withKey = nil
		}
		out, stderr, code := runEntry(t, home, fab, withKey, args...)
		if code != 2 || ranTripwire(out, code) || stderr == "" {
			t.Errorf("%v: code %d out %q stderr %q", args, code, out, stderr)
		}
	}
	var loaded routeTable
	doc, _ := json.Marshal(table)
	if err := json.Unmarshal(doc, &loaded); err != nil {
		t.Fatal(err)
	}
	if bad := loaded.unserved(t.TempDir()); len(bad) != 0 {
		t.Errorf("the door would refuse: %v", bad)
	}
}

// `fab work claim|release|stash` are one call each to fleetd's work.VERB on the release's fleet socket, the argv whole; a
// routed lease verb with no seat key says so, and bare `fab work` stays not yet, in words.
func TestFabWorkLeaseVerbsGoToTheFleetSocket(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"] = map[string]string{"fab work list": "new", "fab work claim": "new", "fab work release": "new",
		"fab work stash": "new"}
	table["not_yet"] = map[string]any{"fab work": map[string]string{}}
	table["domains"] = map[string]any{"work": map[string]any{"prefix": "fab work", "writer": "new",
		"reads": []string{"fab work list"}, "written_by": []string{"fab work claim", "fab work release", "fab work stash"}}}
	estate, entry := plantPair(t, client, table)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	if err := os.WriteFile(filepath.Join(estate, "releases", testNew, fabcBinary), []byte("#!/bin/sh\necho \"fabc $*\" >&2\nexit 2\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	home, err := os.MkdirTemp("", "wv")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	_, captured, stop := fakeFleetdAuth(t, filepath.Join(home, "_global", "fleetd-front"))
	defer stop()
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}
	for _, args := range [][]string{{"work", "release", "room", "--repo", "/r", "--lease", "abc"},
		{"work", "claim", "room", "--ttl", "4h"}, {"work", "stash", "push", "msg"}} {
		out, stderr, code := runEntry(t, home, fab, key, args...)
		_, req := captured.snapshot()
		if req == nil || req["op"] != "work."+args[1] {
			t.Fatalf("%v: fleetd saw %v; code %d out %q stderr %q", args, req, code, out, stderr)
		}
		if sent, _ := req["args"].([]any); len(sent) != len(args)-2 || sent[0] != args[2] {
			t.Errorf("%v: args sent %v", args, req["args"])
		}
		if code != 2 || strings.Contains(stderr, "not in fleet 0.1 yet") {
			t.Errorf("%v: code %d out %q stderr %q", args, code, out, stderr)
		}
	}
	_, stderr, code := runEntry(t, home, fab, nil, "work", "release", "room", "--lease", "abc")
	if code != 2 || !strings.Contains(stderr, "no seat key") {
		t.Errorf("no key: code %d stderr %q", code, stderr)
	}
	_, stderr, code = runEntry(t, home, fab, key, "work")
	if code != 2 || !strings.Contains(stderr, "fab work: not in fleet 0.1 yet") {
		t.Errorf("bare: code %d stderr %q", code, stderr)
	}
	var loaded routeTable
	doc, _ := json.Marshal(table)
	if err := json.Unmarshal(doc, &loaded); err != nil {
		t.Fatal(err)
	}
	if bad := loaded.unserved(t.TempDir()); len(bad) != 0 {
		t.Errorf("the door would refuse: %v", bad)
	}
}

// `fab work gc` and gen 1's `fab work reap` are one call to fleetd's work.gc and work.reap, the same pass; bare `fab work` prints the work verbs, exit 2 as
// gen 1's did (--help is the read client's), and a gen 1 work verb with its own not_yet row still says so.
func TestFabWorkGcReapAndBare(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"] = map[string]string{"fab work list": "new", "fab work gc": "new", "fab work reap": "new", "fab work": "new"}
	table["not_yet"] = map[string]any{"fab work map": map[string]string{}}
	estate, entry := plantPair(t, client, table)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	if err := os.WriteFile(filepath.Join(estate, "releases", testNew, fabcBinary), []byte("#!/bin/sh\necho \"fabc $*\" >&2\nexit 2\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	home, err := os.MkdirTemp("", "wg")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	_, captured, stop := fakeFleetdAuth(t, filepath.Join(home, "_global", "fleetd-front"))
	defer stop()
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}
	for _, args := range [][]string{{"work", "gc", "--apply", "--repo", "/r"}, {"work", "reap", "--apply"}} {
		out, stderr, code := runEntry(t, home, fab, key, args...)
		_, req := captured.snapshot()
		if req == nil || req["op"] != "work."+args[1] {
			t.Fatalf("%v: fleetd saw %v; code %d out %q stderr %q", args, req, code, out, stderr)
		}
		if sent, _ := req["args"].([]any); len(sent) != len(args)-2 || sent[0] != "--apply" {
			t.Errorf("%v: args sent %v", args, req["args"])
		}
	}
	_, stderr, code := runEntry(t, home, fab, key, "work")
	if code != 2 || !strings.Contains(stderr, "usage: fab work <verb>") || !strings.Contains(stderr, "gc [--apply]") {
		t.Errorf("bare: code %d stderr %q", code, stderr)
	}
	// Asked-for help is local: the bundled read client answers it (fronthelp.go nativeReadHelp), here its stub.
	_, stderr, _ = runEntry(t, home, fab, key, "work", "--help")
	if !strings.Contains(stderr, "fabc") {
		t.Errorf("bare help: stderr %q", stderr)
	}
	_, stderr, code = runEntry(t, home, fab, key, "work", "frobnicate")
	if code != 2 || !strings.Contains(stderr, `"frobnicate" is not a work verb`) {
		t.Errorf("unknown: code %d stderr %q", code, stderr)
	}
	_, stderr, code = runEntry(t, home, fab, key, "work", "map")
	if code != 2 || !strings.Contains(stderr, "fab work map: not in fleet 0.1 yet") {
		t.Errorf("map: code %d stderr %q", code, stderr)
	}
}

// The shipped table names no node: `fab WORD -- CMD` reaches a node by the words the host's local-names file lists under
// `fab-pins`, its own inventory. Without the key a node word is an unknown word.
func TestNodeWordsComeFromTheHostsLocalNamesNotTheTable(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var keys map[string]json.RawMessage
	if err := json.Unmarshal(raw, &keys); err != nil {
		t.Fatal(err)
	}
	if _, named := keys["pins"]; named {
		t.Error("routes.json names node words again: a node is the host's inventory, never the shipped table's")
	}
	release := t.TempDir()
	if err := os.WriteFile(filepath.Join(release, routesFile), raw, 0o644); err != nil {
		t.Fatal(err)
	}
	home := freshFabEnv(t)
	table, err := readRoutes(release)
	if err != nil {
		t.Fatal(err)
	}
	if verb, route := table.route("fab", []string{"node-a", "--", "make"}); verb != "" || route != routeNone {
		t.Errorf("no local pins: node-a -> %q %q, want no route", verb, route)
	}
	global := filepath.Join(home, ".fleet", "_global")
	if g, err := envhome.GlobalDir(); err == nil {
		global = g
	}
	if err := os.MkdirAll(global, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(global, localNamesFile), []byte(`{"fab-pins": ["node-a"]}`), 0o644); err != nil {
		t.Fatal(err)
	}
	if table, err = readRoutes(release); err != nil {
		t.Fatal(err)
	}
	if verb, route := table.route("fab", []string{"node-a", "--", "make"}); verb != "fab run" || route != table.Routes["fab run"] {
		t.Errorf("node-a pinned locally -> %q %q, want fab run", verb, route)
	}
	if verb, _ := table.route("fab", []string{"node-b", "--", "make"}); verb != "" {
		t.Errorf("an unlisted word -> %q, want no verb", verb)
	}
}

// An unbound `fab run` keeps its normalizing wrap, now the front's own (computeServe): it binds the call's project root and
// execs the client, never fabd/routewrap.py. The routes check takes that wrap.
func TestAnUnboundFabRunTakesItsWrap(t *testing.T) {
	client := buildClient(t)
	table := testTable("old")
	table["routes"] = map[string]string{"fab run": "new"}
	table["wraps"] = map[string]string{"fab run": "fabd/routewrap.py"}
	estate, entry := plantPair(t, client, table)
	release := filepath.Join(estate, "releases", testNew)
	wrap := filepath.Join(release, "fabd", "routewrap.py")
	if err := os.MkdirAll(filepath.Dir(wrap), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(wrap, []byte("#!/bin/sh\necho \"wrap $*\"\nexit 5\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, fabcBinary), []byte("#!/bin/sh\necho \"fabc $FABD_CLIENT_ROOT $*\"\nexit 6\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	root := plantResolver(t, release, home)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	out, stderr, code := runEntry(t, home, fab, nil, "run", "--", "make")
	if code != 6 || strings.TrimSpace(out) != "fabc "+root+" run -- make" {
		t.Fatalf("an unbound fab run did not take its wrap: code %d out %q stderr %q", code, out, stderr)
	}
	var loaded routeTable
	doc, _ := json.Marshal(table)
	if err := json.Unmarshal(doc, &loaded); err != nil {
		t.Fatal(err)
	}
	if bad := loaded.unwrapped(release); len(bad) != 0 {
		t.Errorf("routes check refuses the hop of a verb routed new: %v", bad)
	}
}

// `fab test` routes new (11-08, wt/fabtest): every spelling a seat types reaches fabd through the hop or the compiled client.
func TestFabTestRoutesNewAndNeverAsksForTheOldRelease(t *testing.T) {
	client := buildClient(t)
	table := testTable("old")
	table["routes"] = map[string]string{"fab test": "new", "fab run": "new"}
	table["wraps"] = map[string]string{"fab run": bindHopFile}
	table["pins"] = []string{"node-a"}
	estate, entry := plantPair(t, client, table)
	release := filepath.Join(estate, "releases", testNew)
	for path, body := range map[string]string{
		filepath.Join(release, bindHopFile):               "#!/bin/sh\necho \"hop $*\"\nexit 5\n",
		filepath.Join(release, fabcBinary):                "#!/bin/sh\necho \"fabc $*\"\nexit 6\n",
		filepath.Join(release, "bin", "fabc"):             "#!/bin/sh\necho \"shim $*\"\nexit 7\n",
		filepath.Join(release, "fleetd", "defaults.json"): `{"keys": {"fabd_route.unknown_exit": {"type": "int", "default": 90, "min": 1, "max": 255}}}`,
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Rename(filepath.Join(estate, "releases", testOld), filepath.Join(estate, "gone")); err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	plantResolver(t, release, home)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	pin := "--host node-a --strict named node in the verb"
	// An unbound call binds here (computeroute.go), never through the hop: a host-first line is the pinned verb.
	for _, c := range []struct {
		env  []string
		args []string
		code int
		out  string
	}{
		{nil, []string{"test", "--repo", ".", "--isolated-home", "--", "python3.14", "-m", "tests"}, 6,
			"fabc test --repo . --isolated-home -- python3.14 -m tests"},
		{nil, []string{"node-a", "test", "--", "true"}, 6, "fabc test " + pin + " -- true"},
		{nil, []string{"node-a", "--isolated-home", "--", "bash", "-c", "x"}, 6, "fabc test " + pin + " --isolated-home -- bash -c x"},
		{nil, []string{"test", "--control", "main", "--", "true"}, 6, "fabc test --control main -- true"},
		// A help ask, and a call binding its own fabd, resolve nothing: the front runs the client (computeclient.go).
		{nil, []string{"test", "--help"}, 6, "fabc test --help"},
		// A pinned form's help is this release's own client's (no hop binds a help ask).
		{nil, []string{"node-a", "test", "--help"}, 6, "fabc node-a test --help"},
		{[]string{"FABD_CLIENT_ROOT=/r"}, []string{"test", "--", "true"}, 6, "fabc test -- true"},
		// The same pre-bound run must reach Python-only option ownership, not the compiled parser.
		{[]string{"FABD_CLIENT_ROOT=/r"}, []string{"run", "--hub-port", "7433", "--", "true"}, 7,
			"shim run --hub-port 7433 -- true"},
		{[]string{"FABD_SOCKET=/s"}, []string{"run", "--min-core-speed", "1", "--", "--hub-port"}, 7,
			"shim run --min-core-speed 1 -- --hub-port"},
	} {
		out, stderr, code := runEntry(t, home, fab, c.env, c.args...)
		if code != c.code || strings.TrimSpace(out) != c.out {
			t.Errorf("%v %v: code %d out %q stderr %q, want %d %q", c.env, c.args, code, out, stderr, c.code, c.out)
		}
	}
	var loaded routeTable
	doc, _ := json.Marshal(table)
	if err := json.Unmarshal(doc, &loaded); err != nil {
		t.Fatal(err)
	}
	if bad := loaded.unwrapped(release); len(bad) != 0 {
		t.Errorf("routes check refuses the hop of a verb routed new: %v", bad)
	}
	// The control: a pinned line of no dispatch verb (`fab node-a status`) has no hop, so the compiled client answers it.
	out, stderr, code := runEntry(t, t.TempDir(), fab, nil, "node-a", "status")
	if code != 6 || strings.TrimSpace(out) != "fabc node-a status" {
		t.Errorf("fab node-a status: code %d out %q stderr %q", code, out, stderr)
	}
}

// `fab trunk` and `fleet pr` route new and are served by the compiled client for the fabd a call binds. 11-08: with none bound
// both refused `no fabd bound` on every seat, since the front bound a fabd for the compute verbs only; an unbound call is
// bound to its project's root by the front itself (computeroute.go computeBind; until 12-02 fabd/routewrap.py --bind). A
// bound call, a call naming its own client root, and a help ask still run the client directly; a trunk declaration's
// writer is still Python, so it alone takes the hop.
func TestAnUnboundWorkflowVerbTakesTheBindHop(t *testing.T) {
	client := buildClient(t)
	table := testTable("old")
	table["routes"] = map[string]string{"fab trunk": "new", "fleet pr": "new",
		"fab sleep": "new", "fab down": "new", "fab up": "new", "fab gc": "new", "fab disk": "new", "fab maint": "new",
		"fab maint ask": "new"}
	estate, entry := plantPair(t, client, table)
	release := filepath.Join(estate, "releases", testNew)
	home := t.TempDir()
	plantResolver(t, release, home)
	for path, body := range map[string]string{
		filepath.Join(release, bindHopFile):                            "#!/bin/sh\necho \"hop $*\"\nexit 5\n",
		filepath.Join(release, fabcBinary):                             "#!/bin/sh\necho \"fabc $FABD_CLIENT_ROOT $*\"\nexit 6\n",
		filepath.Join(home, "fixture", "fabd-client", routeClientFile): "{}",
	} {
		if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(body), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	own := filepath.Join(home, "fixture", "fabd-client")
	bound := t.TempDir()
	fab := filepath.Join(filepath.Dir(entry), "fab")
	for _, c := range []struct {
		bin  string
		env  []string
		args []string
		code int
		out  string
	}{
		{fab, nil, []string{"trunk", "declare", "--ref", "refs/heads/main"}, 5, "hop --bind -- trunk declare --ref refs/heads/main"},
		{fab, nil, []string{"sleep", "fixture", "--project", "fixture"}, 6, "fabc " + own + " sleep fixture --project fixture"},
		{fab, nil, []string{"down", "fixture", "--no-poweroff", "--project", "fixture"}, 6, "fabc " + own + " down fixture --no-poweroff --project fixture"},
		{fab, nil, []string{"up", "fixture", "--project", "fixture"}, 6, "fabc " + own + " up fixture --project fixture"},
		// 11-14 (task/12200): the node verbs refused `no fabd bound` where `fab whoami` bound; a three-word verb keeps its word.
		{fab, nil, []string{"gc", "fixture", "--project", "fixture"}, 6, "fabc " + own + " gc fixture --project fixture"},
		{fab, nil, []string{"disk", "--json", "--project", "fixture"}, 6, "fabc " + own + " disk --json --project fixture"},
		{fab, nil, []string{"maint", "ask", "fixture", "--project", "fixture"}, 6, "fabc " + own + " maint ask fixture --project fixture"},
		// From no registered project's checkout, naming none: refused by name, nothing run.
		{fab, nil, []string{"sleep", "fixture"}, 2, ""},
		{fab, []string{"FABD_CLIENT_ROOT=" + bound}, []string{"gc", "fixture"}, 6, "fabc " + bound + " gc fixture"},
		{fab, []string{"FABD_CLIENT_ROOT=" + bound}, []string{"sleep", "fixture"}, 6, "fabc " + bound + " sleep fixture"},
		{entry, nil, []string{"pr", "reviews", "7", "--project", "fixture"}, 6, "fabc " + own + " pr reviews 7 --project fixture"},
		{entry, []string{"FABD_CLIENT_ROOT=" + bound}, []string{"pr", "reviews", "7"}, 6, "fabc " + bound + " pr reviews 7"},
		// A declaration writes the call's checkout, so it takes the hop even when bound (routewrap.py trunk_declare).
		{fab, nil, []string{"trunk", "declare", "--client-root", "/r", "--ref", "refs/heads/main"}, 5,
			"hop --bind -- trunk declare --client-root /r --ref refs/heads/main"},
		{fab, []string{"FABD_CLIENT_ROOT=" + bound}, []string{"trunk", "declare", "--ref", "refs/heads/main"}, 5,
			"hop --bind -- trunk declare --ref refs/heads/main"},
		{entry, nil, []string{"pr", "--help"}, 6, "fabc  pr --help"},
	} {
		out, stderr, code := runEntry(t, home, c.bin, c.env, c.args...)
		if code != c.code || strings.TrimSpace(out) != c.out {
			t.Errorf("%v %v: code %d out %q stderr %q, want %d %q", c.env, c.args, code, out, stderr, c.code, c.out)
		}
	}
	shipped := &routeTable{Routes: map[string]string{"fab trunk": routeNew, "fleet pr": routeNew}}
	if err := os.Rename(filepath.Join(release, bindHopFile), filepath.Join(release, "fabd", "moved")); err != nil {
		t.Fatal(err)
	}
	if bad := shipped.unserved(release); len(bad) != 0 {
		t.Errorf("the front binds an unbound workflow call itself, so a release with no hop file still serves it: %v", bad)
	}
	// A try copy carries no hop: a workflow call binds as before, and a declaration goes to the client.
	out, stderr, code := runEntry(t, home, entry, nil, "pr", "reviews", "7", "--project", "fixture")
	if code != 6 || strings.TrimSpace(out) != "fabc "+own+" pr reviews 7 --project fixture" {
		t.Errorf("no hop in the release: code %d out %q stderr %q", code, out, stderr)
	}
}

// A host-first fab line spells a pinned `fab test|build --host NODE`, so it takes that verb's wrap, the hop. A word a route
// names keeps its own verb, and a host line of another verb takes none.
func TestAHostFirstFabRunTakesTheWrapOfItsVerb(t *testing.T) {
	shipped := shippedTable(t)
	shipped.Pins = append(shipped.Pins, "node-a")
	hop := bindHopFile
	if shipped.Routes["fab test"] != routeNew || shipped.Wraps["fab test"] != "" || shipped.Wraps["fab build"] != "" {
		t.Fatalf("fab test and fab build are native with no wrap: routes=%v wraps=%v", shipped.Routes, shipped.Wraps)
	}
	if got := shipped.wrapOf("fab", []string{"test", "--", "true"}); got != "" {
		t.Fatalf("native fab test takes no wrap: %q", got)
	}
	for _, args := range [][]string{
		{"node-b", "test", "--isolated-home", "--repo", "r", "--", "true"},
		{"node-a", "test", "--repo", "r", "--", "true"},
		{"node-b", "build", "--artifact", "a", "--", "make"},
		{"node-a", "--", "make"},
		{"node-a", "--isolated-home", "--", "bash", "-c", "x"}, // gen 1 landfast's own pin (routewrap.py host_form)
	} {
		if got := shipped.wrapOf("fab", args); got != hop {
			t.Errorf("fab %s -> wrap %q, want %q", strings.Join(args, " "), got, hop)
		}
	}
	if got := shipped.wrapOf("fab", []string{"node-a", "run", "--", "make"}); got != shipped.Wraps["fab run"] || got == "" {
		t.Errorf("fab node-a run -> wrap %q, want fab run's %q", got, shipped.Wraps["fab run"])
	}
	for _, args := range [][]string{
		{"task", "test"}, {"node-b", "status"}, {"node-a", "kill", "x"}, {"--repo", "test"}, {"node-b"},
		{"node-b", "--isolated-home", "x"},
	} {
		if got := shipped.wrapOf("fab", args); got != "" {
			t.Errorf("fab %s -> wrap %q, want none", strings.Join(args, " "), got)
		}
	}
	if got := shipped.wrapOf("fleet", []string{"node-b", "test"}); got != "" {
		t.Errorf("fleet node-b test -> wrap %q, want none", got)
	}
}

// `fleet land`'s writes are served by this release's land/lander.py, exec'd in the caller's own process with the spelling
// first: no wrap, no service call. Its reads and help are the front's own (landread.go) and never exec it; every other argv,
// a refusal or an unknown subverb included, execs it whole. A release whose
// file is missing or not executable is one `routes check` refuses.
func TestAReleaseScriptVerbExecsItsFile(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"] = map[string]string{"fleet land": "new"}
	table["domains"] = map[string]any{"land_run": map[string]any{"prefix": "fleet land", "writer": "new",
		"written_by": []string{"fleet land"}}}
	table["scripts"] = map[string]string{"fleet land": "land/lander.py"}
	estate, entry := plantPair(t, client, table)
	release := filepath.Join(estate, "releases", testNew)
	script := filepath.Join(release, "land", "lander.py")
	if err := os.MkdirAll(filepath.Dir(script), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(script, []byte("#!/bin/sh\necho \"lander $*\"\nexit 4\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{{"land", "--apply", "--past-jam", "task/9"}, {"land", "batch", "a", "b", "--apply"}, {"land", "check"},
		{"land", "status"}, {"land", "show"}} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		want := "lander fleet land " + strings.Join(args[1:], " ")
		if code != 4 || strings.TrimSpace(out) != want || stderr != "" {
			t.Errorf("fleet %s: code %d out %q stderr %q, want %q", strings.Join(args, " "), code, out, stderr, want)
		}
	}
	for _, args := range [][]string{{"land", "--help"}} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if strings.Contains(out+stderr, "lander ") || !strings.Contains(out+stderr, "usage: fleet land ") {
			t.Errorf("fleet %s: code %d out %q stderr %q, want the front's own usage, never the lander", strings.Join(args, " "),
				code, out, stderr)
		}
	}
	var loaded routeTable
	doc, _ := json.Marshal(table)
	if err := json.Unmarshal(doc, &loaded); err != nil {
		t.Fatal(err)
	}
	if bad := loaded.unserved(release); len(bad) != 0 {
		t.Errorf("routes check refuses a release carrying the script: %v", bad)
	}
	if err := os.Chmod(script, 0o644); err != nil {
		t.Fatal(err)
	}
	if bad := loaded.unserved(release); !slices.Equal(bad, []string{"fleet land (no executable land/lander.py)"}) {
		t.Errorf("a non-executable script: %v", bad)
	}
	loaded.Routes["fleet land"] = "old"
	if bad := loaded.unserved(release); !slices.ContainsFunc(bad, func(b string) bool { return strings.Contains(b, "a script verb routes new") }) {
		t.Errorf("a script verb routed old: %v", bad)
	}
}

// The shipped table's wraps are the hop, a file this tree carries as an executable, around fab verbs routed here.
func TestTheShippedWrapsAreCarried(t *testing.T) {
	shipped := shippedTable(t)
	if bad := shipped.unwrapped(filepath.Join("..", "..", "..")); len(bad) != 0 {
		t.Fatalf("routes check would refuse: %v", bad)
	}
}

// A handler that declines a child spelling answers under the child's own name, never the parent's: "fleet burn
// horizon" of a declined "fleet burn horizon anthropic" is named, while a positional argument (`fleet chat search
// QUERY`) never joins the line — it is a value, not a spelling (the same defect the nine not_yet rows cured for
// their spellings; this is the residue for spellings no row names).
func TestDeclinedSpellingNamesTheChildVerb(t *testing.T) {
	table := &routeTable{
		Routes: map[string]string{"fleet burn": routeNew, "fleet burn roster": routeNew,
			"fleet chat search": routeNew, "fleet chat transport": routeNew},
		NotYet: map[string]notYetRow{"fleet burn calibrate": {}, "fleet burn horizon anthropic": {}},
	}
	for _, c := range []struct {
		verb string
		rest []string
		want string
	}{
		{"fleet burn", []string{"calibrate"}, "fleet burn calibrate"},
		{"fleet burn", []string{"horizon", "anthropic"}, "fleet burn horizon anthropic"},
		{"fleet burn", []string{"horizon", "openai"}, "fleet burn horizon"},
		{"fleet burn", []string{"frobnicate"}, "fleet burn"},
		{"fleet burn", []string{"calibrate", "--json"}, "fleet burn calibrate --json"},
		{"fleet burn", []string{"calibrate", "--count=3"}, "fleet burn calibrate --count"},
		{"fleet chat search", []string{"x", "--zz-made-up"}, "fleet chat search --zz-made-up"},
		{"fleet chat transport", []string{"bogus"}, "fleet chat transport"},
		{"fleet burn", []string{"--json", "extra"}, "fleet burn --json"},
		{"fleet burn", []string{"calibrate", "--", "free text"}, "fleet burn calibrate"},
		{"fleet burn", nil, "fleet burn"},
	} {
		if got := table.declinedSpelling(c.verb, c.rest); got != c.want {
			t.Errorf("declinedSpelling(%q, %q) = %q, want %q", c.verb, c.rest, got, c.want)
		}
	}
}
