package ownkey

import (
	"encoding/json"
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

const (
	pane  = "0::/user.slice/user-1000.slice/user@1000.service/orca_ptys_d.slice/orca_pty_d_9.scope\n"
	front = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/fleetd.service\n"
	timer = "0::/system.slice/nightly.service\n"
	moved = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/fleet-escape-run-p7-i8.scope\n"
)

// danger: login: an agent acts with the administrator's key, or a unit given that key by its own file loses it. What each
// program then proves itself with is cmd/fleet's TestAnAgentProvesItselfWithItsOwnKeyInEveryProgram.
func TestTheAgentTakesItsOwnKeyInsteadOfTheAdministrators(t *testing.T) {
	global := t.TempDir()
	touch := func(path string, body ...string) string {
		t.Helper()
		if err := os.MkdirAll(filepath.Dir(path), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(path, []byte(strings.Join(append(body, "{}")[:1], "")), 0o600); err != nil {
			t.Fatal(err)
		}
		return path
	}
	admin := touch(filepath.Join(global, FrontDir, seatkey.AdminFile))
	muse := touch(filepath.Join(global, KeyDir, "muse.json"))
	elsewhere := filepath.Join(t.TempDir(), "front")
	other := touch(filepath.Join(elsewhere, seatkey.AdminFile))
	far := t.TempDir() // a seats.key_dir of one's own
	farMuse := touch(filepath.Join(far, "muse.json"))
	farKiri := touch(filepath.Join(far, "kiri.json"))
	touch(filepath.Join(global, KeyDir, "stale.json"))
	named := touch(filepath.Join(far, "named.json"), `{"name":"named"}`)
	touch(filepath.Join(global, KeyDir, "taken.json"), `{"name":"muse"}`)
	touch(filepath.Join(global, KeyDir, "torn.json"), `{"seed_hex":"not-for-print`)
	for link, to := range map[string]string{filepath.Join(global, KeyDir, "linked.json"): muse, filepath.Join(far, "linked.json"): farMuse} {
		if err := os.Symlink(to, link); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.Link(admin, filepath.Join(global, KeyDir, "same.json")); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct {
		what, cgroup, name, key, mark, socket string
		chosen                                string // what the start said: "" nothing, "none" that there is no key file
		own                                   string
		says                                  string
	}{
		{what: "an agent in its pane", cgroup: pane, name: "muse", key: admin, own: muse},
		{what: "an agent on a Mac, with no cgroup", name: "muse", key: admin, own: muse},
		{what: "an agent that runs inside fleetd.service", cgroup: front, name: "muse", key: admin, mark: "FLEET_SEAT_HARNESS", own: muse},
		{what: "a unit whose file gives it the key and a name", cgroup: timer, name: "muse", key: admin},
		{what: "such a unit after the guard moved it", cgroup: moved, name: "muse", key: admin},
		{what: "an agent in a moved scope", cgroup: moved, name: "muse", key: admin, mark: "CLAUDECODE", own: muse},
		{what: "a unit whose name has no key file", cgroup: timer, name: "ghost", key: admin},
		{what: "an agent with no key file", cgroup: pane, name: "ghost", key: admin, says: "ghost has no key file at " + filepath.Join(global, KeyDir, "ghost.json")},
		{what: "an agent whose key file is the administrator's", cgroup: pane, name: "same", key: admin, says: "is the administrator's key too"},
		{what: "a link to another agent's key", cgroup: pane, name: "linked", key: admin, says: "is a link or no plain file"},
		{what: "a key that says it is another agent's", cgroup: pane, name: "taken", key: admin, says: "says it is another agent's key"},
		{what: "a torn key file", cgroup: pane, name: "torn", key: admin, says: "cannot be read as a key file"},
		{what: "the start's choice over a copy in keys", cgroup: pane, name: "muse", key: admin, chosen: farMuse, own: farMuse},
		{what: "a chosen key that says its agent", cgroup: pane, name: "named", key: admin, chosen: named, own: named},
		{what: "a chosen link to another agent's key", cgroup: pane, name: "linked", key: admin, chosen: filepath.Join(far, "linked.json"), says: "is a link or no plain file"},
		{what: "a choice made for another agent", cgroup: pane, name: "muse", key: admin, chosen: farKiri, says: "is not muse's key file by its name"},
		{what: "a chosen file that is not there, a copy in keys", cgroup: pane, name: "stale", key: admin, chosen: filepath.Join(far, "stale.json"), says: "stale has no key file at " + far},
		{what: "a start with no key file, a copy in keys", cgroup: pane, name: "muse", key: admin, chosen: "none", says: "seats.key_dir is empty"},
		{what: "a unit without a harness mark, and a choice", cgroup: timer, name: "muse", key: admin, chosen: farMuse},
		{what: "the front of FLEETD_SOCK", cgroup: pane, name: "muse", key: other, socket: filepath.Join(elsewhere, "run", "fleetd.sock"), own: muse},
		{what: "any other file", cgroup: pane, name: "muse", key: other},
		{what: "its own file", cgroup: pane, name: "muse", key: muse},
		{what: "a person's terminal", cgroup: pane, key: admin},
		{what: "a word that names no seat", cgroup: pane, name: "../muse", key: admin},
	} {
		env := map[string]string{"FLEET_CHAT_NAME": c.name, "FLEETD_KEY_FILE": c.key, "FLEETD_SOCK": c.socket, c.mark: "1"}
		if c.chosen != "" {
			env[Chosen] = strings.TrimPrefix(c.chosen, "none")
		}
		own, why := instead(c.cgroup, global, func(k string) (string, bool) { v, ok := env[k]; return v, ok })
		if own != c.own || (why != "") != (c.says != "") || !strings.Contains(why, c.says) || strings.Contains(why, "not-for-print") {
			t.Errorf("%s: own %q why %q, want %q and %q", c.what, own, why, c.own, c.says)
		}
	}
}

// A --key-file is the caller's word, before any `--` only: after it, the words are another program's.
func TestAKeyFileFlagIsReadBeforeTheDashes(t *testing.T) {
	for line, want := range map[string]bool{"chat read --key-file k": true, "chat read --key-file=k": true, "whoami -key-file k": true,
		"chat post a-line": false, "secrets run REF -- tool --key-file k": false} {
		if got := namesKey(strings.Fields(line)); got != want {
			t.Errorf("%q: %t, want %t", line, got, want)
		}
	}
}

// The front's state root is where the shipped route table puts its socket.
func TestTheFrontDirIsTheRouteTables(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join(testdir.Dir(t), "routes.json"))
	if err != nil {
		t.Fatal(err)
	}
	var table struct {
		Services map[string]struct {
			Product, Socket string
		}
	}
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	seen := 0
	for _, service := range table.Services {
		if service.Product == "fleet" {
			seen++
			if got := sock.StateRoot(service.Socket); got != FrontDir {
				t.Errorf("routes.json puts the front in %q, FrontDir is %q", got, FrontDir)
			}
		}
	}
	if seen == 0 {
		t.Fatal("routes.json names no fleet service")
	}
}

// danger: refusal: a renamed agent running with old FLEET_CHAT_NAME and the admin key would fail to resolve its own current key file
func TestOwnKeyResolvesRenamedSeat(t *testing.T) {
	global := t.TempDir()
	admin := filepath.Join(global, FrontDir, "admin-key.json")
	newKey := filepath.Join(global, KeyDir, "new-muse.json")
	for _, f := range []struct{ p, b string }{
		{admin, `{"name":"admin","secret":"x"}`},
		{newKey, `{"name":"new-muse","secret":"y"}`},
		{filepath.Join(global, ".state", "actors.json"), `{"by_name":{"old-muse":"a1"},"actors":{"a1":{"canonical_name":"new-muse"}}}`},
	} {
		if err := os.MkdirAll(filepath.Dir(f.p), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(f.p, []byte(f.b), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	pane := "0::/user.slice/user-1000.slice/session-1.scope\n"
	env := map[string]string{"FLEET_CHAT_NAME": "old-muse", "FLEETD_KEY_FILE": admin}
	own, why := instead(pane, global, func(k string) (string, bool) { v, ok := env[k]; return v, ok })
	if own != newKey || why != "" {
		t.Fatalf("instead for renamed seat: own=%q why=%q, want %q", own, why, newKey)
	}
	// A live seat record under old-muse keeps old-muse as its own name (matches Rust Register::peek_map).
	liveRec := filepath.Join(global, FrontDir, "seats", "old-muse.json")
	if err := os.MkdirAll(filepath.Dir(liveRec), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(liveRec, []byte(`{"seat":"old-muse"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if got := CurrentName(global, "old-muse"); got != "old-muse" {
		t.Fatalf("live seat record should keep old-muse as itself, got %q", got)
	}
}

// danger: refusal: Rust writes `.renamed-to` (RENAMED_MARK), not `.renamed_to`; a renamed stub whose folder holds `.renamed-to` must resolve to the current name.
func TestOwnKeyRenamedStubDotRenamedToResolvesToCurrentName(t *testing.T) {
	global := t.TempDir()
	oldDir := filepath.Join(global, "seats", "old-qwen")
	legacyDir := filepath.Join(global, "seats", "old-legacy")
	selfDir := filepath.Join(global, "seats", "old-self")
	admin := filepath.Join(global, FrontDir, "admin-key.json")
	newKey := filepath.Join(global, KeyDir, "new-qwen.json")
	stubJSON, err := json.Marshal(map[string]any{
		"directory":     oldDir,
		"imported_from": map[string]any{"from": oldDir},
	})
	if err != nil {
		t.Fatal(err)
	}
	selfStubJSON, err := json.Marshal(map[string]any{
		"directory":     selfDir,
		"imported_from": map[string]any{"from": selfDir},
	})
	if err != nil {
		t.Fatal(err)
	}
	for _, f := range []struct{ p, b string }{
		{admin, `{"name":"admin","secret":"x"}`},
		{newKey, `{"name":"new-qwen","secret":"y"}`},
		{filepath.Join(global, ".state", "actors.json"), `{"by_name":{"old-qwen":"a1","old-legacy":"a2","old-self":"a3"},"actors":{"a1":{"canonical_name":"new-qwen"},"a2":{"canonical_name":"new-legacy"},"a3":{"canonical_name":"new-self"}}}`},
		{filepath.Join(oldDir, ".renamed-to"), "new-qwen\n"},
		{filepath.Join(global, FrontDir, "seats", "old-qwen.json"), string(stubJSON)},
		{filepath.Join(legacyDir, "spawn.json"), `{}`},
		{filepath.Join(legacyDir, ".renamed-to"), "new-legacy\n"},
		{filepath.Join(selfDir, ".renamed-to"), "old-self\n"},
		{filepath.Join(global, FrontDir, "seats", "old-self.json"), string(selfStubJSON)},
	} {
		if err := os.MkdirAll(filepath.Dir(f.p), 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(f.p, []byte(f.b), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	if got := CurrentName(global, "old-qwen"); got != "new-qwen" {
		t.Fatalf("renamed stub with .renamed-to: CurrentName=%q, want %q", got, "new-qwen")
	}
	env := map[string]string{"FLEET_CHAT_NAME": "old-qwen", "FLEETD_KEY_FILE": admin}
	own, why := instead(pane, global, func(k string) (string, bool) { v, ok := env[k]; return v, ok })
	if own != newKey || why != "" {
		t.Fatalf("instead for renamed stub: own=%q why=%q, want %q", own, why, newKey)
	}
	if got := CurrentName(global, "old-legacy"); got != "new-legacy" {
		t.Fatalf("legacy folder with .renamed-to: CurrentName=%q, want %q", got, "new-legacy")
	}
	if got := CurrentName(global, "old-self"); got != "old-self" {
		t.Fatalf("self-pointing .renamed-to must stay fail-closed: CurrentName=%q, want %q", got, "old-self")
	}
}
