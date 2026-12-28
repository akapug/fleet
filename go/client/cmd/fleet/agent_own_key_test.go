package main

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/seatkey"
)

// keyFront is a front that answers no call and notes the public key each one was proved with.
func keyFront(t *testing.T, socket string) chan string {
	t.Helper()
	if err := os.MkdirAll(filepath.Dir(socket), 0o700); err != nil {
		t.Fatal(err)
	}
	ln, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { ln.Close() })
	proved := make(chan string, 64)
	go func() {
		for {
			conn, err := ln.Accept()
			if err != nil {
				return
			}
			_ = conn.SetDeadline(time.Now().Add(5 * time.Second))
			var hello, req map[string]any
			if proto.ReadFrame(conn, &hello) == nil && proto.WriteFrame(conn, map[string]any{"ok": true, "proto": proto.Version,
				"server": "fake-front", "min_proto": 1, "max_proto": 1, "domain_id": "d", "challenge": "c"}) == nil && proto.ReadFrame(conn, &req) == nil {
				auth, _ := req["auth"].(map[string]any)
				key, _ := auth["key"].(string)
				proved <- key
				_ = proto.WriteFrame(conn, map[string]any{"ok": false, "error": "invalid_request", "detail": "refused for the test"})
			}
			conn.Close()
		}
	}()
	return proved
}

// danger: login: a line of the shell profile (the installer's, up to 0.1.8) sets the administrator's key over the one fleet
// gave an agent, and all the agent does is done as the administrator (job_95d2bef9ea48e555a561d8af: its chat rows read
// "admin", and each of its waiters was stopped). Each program runs as it is shipped, against a front that notes the key.
func TestAnAgentProvesItselfWithItsOwnKeyInEveryProgram(t *testing.T) {
	table := testTable("new")
	table["routes"] = map[string]string{"fleet seat identity-status": "new", "fab goal": "new", "fab capacity": "new"}
	table["domains"] = map[string]any{"seat": map[string]any{"prefix": "fleet seat", "writer": "new"},
		"goal": map[string]any{"prefix": "fab goal", "writer": "new"}, "capacity": map[string]any{"prefix": "fab capacity", "writer": "new"}}
	table["services"] = map[string]any{"fleetd": map[string]any{"product": "fleet", "socket": "fleetd-front/run/fleetd.sock", "timeout_ms": 5000}}
	estate, fleet := plantPair(t, buildClient(t), table)
	bin := filepath.Join(estate, "releases", testNew, "bin")
	fabc := filepath.Join(bin, "fabc-client")
	build := exec.Command("go", "build", "-o", fabc, "../fabc")
	build.Env = startEnv
	if out, err := build.CombinedOutput(); err != nil {
		t.Fatalf("go build fabc: %v\n%s", err, out)
	}

	home, err := os.MkdirTemp("", "ok") // a socket's path is short
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(home) })
	state := filepath.Join(home, "_global", "fleetd-front")
	socket := filepath.Join(state, "run", "fleetd.sock")
	proved := keyFront(t, socket)
	if err := os.MkdirAll(filepath.Join(home, "_global", "keys"), 0o700); err != nil {
		t.Fatal(err)
	}
	// kiri was started with a seats.key_dir of one's own: far is its key, stale an old copy that stayed in keys.
	far, stale := filepath.Join(home, "far", "kiri.json"), filepath.Join(home, "_global", "keys", "kiri.json")
	if err := os.Mkdir(filepath.Dir(far), 0o700); err != nil {
		t.Fatal(err)
	}
	admin, muse, other := filepath.Join(state, "admin-key.json"), filepath.Join(home, "_global", "keys", "muse.json"), filepath.Join(home, "other.json")
	who := map[string]string{}
	for name, path := range map[string]string{"admin": admin, "muse": muse, "other": other, "kiri": far, "stale": stale} {
		public, err := seatkey.Mint(path)
		if err != nil {
			t.Fatal(err)
		}
		who[public] = name
	}
	link := filepath.Join(home, "profile-key.json")
	if err := os.Symlink(admin, link); err != nil {
		t.Fatal(err)
	}

	linked := filepath.Join(home, "far", "linked.json")
	if err := os.Symlink(muse, linked); err != nil {
		t.Fatal(err)
	}

	const line = `export FLEETD_KEY_FILE="${FLEETD_KEY_FILE:-$HOME/.fleet/_global/fleetd-front/admin-key.json}"`
	for _, program := range []struct {
		name, path string
		verb       []string
	}{
		{"fleet", fleet, []string{"seat", "identity-status"}},
		{"fab", filepath.Join(filepath.Dir(fleet), "fab"), []string{"goal"}},
		{"fleetc", filepath.Join(bin, "fleetc"), []string{"session-whoami"}},
		{"fabc", fabc, []string{"task", "list"}},
	} {
		for _, c := range []struct {
			what, name, key string
			chosen          string // the start's FLEET_SEAT_KEY_FILE; "" as from a fleetd that sets none
			args            []string
			want            string
			says            int
		}{
			{"an agent, the administrator's key", "muse", admin, "", nil, "muse", 0},
			{"the same key by another path", "muse", link, "", nil, "muse", 0},
			{"the flag names the administrator's key", "muse", admin, "", []string{"--key-file", admin}, "admin", 0},
			{"the flag names another key", "muse", admin, "", []string{"--key-file", other}, "other", 0},
			{"an agent with no key file", "ghost", admin, "", nil, "admin", 1},
			{"an agent with no key file, and the flag", "ghost", admin, "", []string{"--key-file", admin}, "admin", 0},
			{"a key of another file", "muse", other, "", nil, "other", 0},
			{"a person's terminal", "", admin, "", nil, "admin", 0},
			{"a key in a folder of one's own, an old copy in keys", "kiri", admin, far, nil, "kiri", 0},
			{"a link to another agent's key", "linked", admin, linked, nil, "admin", 1},
			{"a choice, and the flag", "kiri", admin, far, []string{"--key-file", other}, "other", 0},
			{"a person's terminal, and a choice", "", admin, far, nil, "admin", 0},
		} {
			env := []string{"HOME=" + home, "FLEETD_SOCK=" + socket, "FLEETD_KEY_FILE=" + c.key}
			if c.chosen != "" {
				env = append(env, "FLEET_SEAT_KEY_FILE="+c.chosen)
			}
			if c.name != "" {
				env = append(env, "FLEET_CHAT_NAME="+c.name, "FLEET_SEAT_HARNESS=claude-native")
			}
			out, stderr, code := runEntry(t, home, program.path, env, append(slices.Clone(program.verb), c.args...)...)
			var got []string
			for len(proved) > 0 {
				got = append(got, who[<-proved])
			}
			if strings.Join(slices.Compact(got), " ") != c.want {
				t.Errorf("%s, %s: proved as %q, want %s (exit %d, %q %q)", program.name, c.what, got, c.want, code, out, stderr)
			}
			if n := strings.Count(stderr, line); n != c.says {
				t.Errorf("%s, %s: %d lines name the profile's line, want %d: %q", program.name, c.what, n, c.says, stderr)
			}
		}
	}

	// `fab` becomes fabc by an exec: the two say the line once.
	_, stderr, _ := runEntry(t, home, filepath.Join(filepath.Dir(fleet), "fab"),
		[]string{"HOME=" + home, "FLEETD_SOCK=" + socket, "FLEETD_KEY_FILE=" + admin, "FLEET_CHAT_NAME=ghost", "FLEET_SEAT_HARNESS=claude-native"}, "capacity")
	if n := strings.Count(stderr, line); n != 1 {
		t.Errorf("fab, then fabc: %d lines name the profile's line, want 1: %q", n, stderr)
	}
}
