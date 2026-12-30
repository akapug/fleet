package main

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

// TestRefusingClientHelper is the client of a release in TestRefusalRunsTheFrontsClientOnce: this test binary, copied to
// releases/<name>/bin/fleetc, refusing a flag it does not read.
func TestRefusingClientHelper(t *testing.T) {
	if os.Getenv("FLEET_TEST_REFUSING_CLIENT") != "1" {
		return // started by hand it has nothing to refuse; a skip here is a test without an answer in every round of main
	}
	chatRefuseUnknownFlag("fleet chat wait", chatFlags{"follow": false}, []string{"--bundle", "600"})
}

func TestRefusalRunsTheFrontsClientOnce(t *testing.T) {
	self, err := os.ReadFile("/proc/self/exe")
	if err != nil {
		t.Skip(err)
	}
	const refusal = "fleet chat wait: unknown flag --bundle"
	for _, tc := range []struct {
		name   string
		front  []string // what each hello in turn says the front's release is
		next   string   // releases/new/bin/fleetc: a script that says its words, or "" for a client that refuses too
		said   string
		asked  int32
		status int
	}{
		{name: "another release knows the word", front: []string{"new"}, next: "#!/bin/sh\necho \"new client: $*\"\n", said: "new client: -test.run=^TestRefusingClientHelper$", asked: 1},
		{name: "the same release refuses as before", front: []string{"old"}, next: "#!/bin/sh\necho ran\n", said: refusal, asked: 1, status: 2},
		{name: "both refuse and it ends", front: []string{"new", "old", "new"}, said: refusal, asked: 1, status: 2},
	} {
		t.Run(tc.name, func(t *testing.T) {
			root, err := os.MkdirTemp("", "fr-") // stay below Unix socket's path limit
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(root) })
			for _, release := range []string{"old", "new"} {
				body := self
				if release == "new" && tc.next != "" {
					body = []byte(tc.next)
				}
				bin := filepath.Join(root, "releases", release, "bin")
				if err := os.MkdirAll(bin, 0o700); err != nil {
					t.Fatal(err)
				}
				if err := os.WriteFile(filepath.Join(bin, "fleetc"), body, 0o700); err != nil {
					t.Fatal(err)
				}
			}
			socket := filepath.Join(root, "s")
			listener, err := net.Listen("unix", socket)
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = listener.Close() })
			var asked atomic.Int32
			go func() {
				for {
					conn, err := listener.Accept()
					if err != nil {
						return
					}
					var hello map[string]any
					if proto.ReadFrame(conn, &hello) == nil {
						release := tc.front[min(int(asked.Add(1))-1, len(tc.front)-1)]
						_ = proto.WriteFrame(conn, map[string]any{
							"ok": true, "proto": proto.Version, "min_proto": proto.Version, "max_proto": proto.Version,
							"server": "fake", "release": release, "instance_id": "i",
						})
					}
					_ = conn.Close()
				}
			}()
			call := exec.Command(filepath.Join(root, "releases", "old", "bin", "fleetc"), "-test.run=^TestRefusingClientHelper$")
			call.Env = append(os.Environ(), "FLEET_TEST_REFUSING_CLIENT=1", "FLEETD_SOCK="+socket, "FLEET_CHAT_NAME=", refusalRetriedEnv+"=")
			out, _ := call.CombinedOutput()
			said := string(out)
			if !strings.Contains(said, tc.said) || strings.Count(said, refusal) > 1 || call.ProcessState.ExitCode() != tc.status || asked.Load() != tc.asked {
				t.Fatalf("exit %d, front asked %d times, said:\n%s", call.ProcessState.ExitCode(), asked.Load(), said)
			}
		})
	}
}

// danger: refusal: a renamed pinned seat would ignore front-seats/<new> and hand off into the wrong release
func TestFrontReleaseRespectsRenamedSeatPin(t *testing.T) {
	self, err := os.ReadFile("/proc/self/exe")
	if err != nil {
		t.Skip(err)
	}
	root, err := os.MkdirTemp("", "fr-ren-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(root) })
	for _, release := range []string{"old", "new"} {
		body := self
		if release == "new" {
			body = []byte("#!/bin/sh\necho \"hand-off-ran\"\n")
		}
		bin := filepath.Join(root, "releases", release, "bin")
		if err := os.MkdirAll(bin, 0o700); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(bin, "fleetc"), body, 0o700); err != nil {
			t.Fatal(err)
		}
	}
	if err := os.MkdirAll(filepath.Join(root, "front-seats"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink(filepath.Join("..", "releases", "old"), filepath.Join(root, "front-seats", "new-seat")); err != nil {
		t.Fatal(err)
	}
	home := t.TempDir()
	state := filepath.Join(home, "_global", ".state")
	if err := os.MkdirAll(state, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, "actors.json"),
		[]byte(`{"by_name":{"old-seat":"a1"},"actors":{"a1":{"canonical_name":"new-seat"}}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	socket := filepath.Join(root, "s")
	listener, err := net.Listen("unix", socket)
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = listener.Close() })
	var asked atomic.Int32
	go func() {
		for {
			conn, err := listener.Accept()
			if err != nil {
				return
			}
			var hello map[string]any
			if proto.ReadFrame(conn, &hello) == nil {
				asked.Add(1)
				_ = proto.WriteFrame(conn, map[string]any{
					"ok": true, "proto": proto.Version, "min_proto": proto.Version, "max_proto": proto.Version,
					"server": "fake", "release": "new", "instance_id": "i",
				})
			}
			_ = conn.Close()
		}
	}()
	call := exec.Command(filepath.Join(root, "releases", "old", "bin", "fleetc"), "-test.run=^TestRefusingClientHelper$")
	call.Env = append(os.Environ(), "FLEET_TEST_REFUSING_CLIENT=1", "FLEETD_SOCK="+socket, "FLEET_HOME="+home, "FLEET_CHAT_NAME=old-seat", refusalRetriedEnv+"=")
	out, _ := call.CombinedOutput()
	said := string(out)
	if strings.Contains(said, "hand-off-ran") || asked.Load() != 0 || call.ProcessState.ExitCode() != 2 {
		t.Fatalf("renamed pinned seat should not hand off: exit=%d asked=%d said=%q", call.ProcessState.ExitCode(), asked.Load(), said)
	}
}
