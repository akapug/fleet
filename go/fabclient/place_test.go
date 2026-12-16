package fabclient

import (
	"encoding/json"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// A client root bound to fabd's place names no address: each bind dials where the fleet settings say fabd runs. These
// port gen3's tests/fabd/test_fabd_place_door.py PlaceDoor cases (gates 4569499c59 red, e5c09413c8 green).

// gone is TEST-NET-1: an address no host answers, standing in for the node fabd left.
const gone = "192.0.2.13"

// placeSettings writes a fleet home whose _global/settings.json is the site overrides `fleet settings set` writes, and
// returns it (the FLEET_HOME a bind reads).
func placeSettings(t *testing.T, settings map[string]any) string {
	t.Helper()
	home := t.TempDir()
	if err := os.MkdirAll(filepath.Join(home, "_global"), 0o755); err != nil {
		t.Fatal(err)
	}
	body, err := json.Marshal(settings)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(home, "_global", "settings.json"), body, 0o600); err != nil {
		t.Fatal(err)
	}
	return home
}

// placeRoot writes a bound client root whose gateway is `gateway` plus the fixture's user/identity/known_hosts, and
// returns its path.
func placeRoot(t *testing.T, gateway map[string]any) string {
	t.Helper()
	root := t.TempDir()
	for _, name := range []string{"id", "id.pub", "kh"} {
		body := "x\n"
		if name == "id.pub" {
			body = "ssh-ed25519 AAAAplacefixture fixture\n"
		}
		if err := os.WriteFile(filepath.Join(root, name), []byte(body), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	door := map[string]any{"user": "u", "identity": "id", "known_hosts": "kh", "ssh_connect_timeout_s": 5, "ssh_persist_s": 0}
	for k, v := range gateway {
		door[k] = v
	}
	conf := map[string]any{"gateway": door, "project": "notary", "repo": "seats"}
	body, err := json.Marshal(conf)
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(root, "fabd-client.json"), body, 0o600); err != nil {
		t.Fatal(err)
	}
	return root
}

// bound binds a root whose gateway is `gateway` against a fleet home carrying `settings`.
func bound(t *testing.T, gateway, settings map[string]any) (*Binding, error) {
	t.Helper()
	home := placeSettings(t, settings)
	t.Setenv("FLEET_HOME", home)
	t.Setenv("MELD_HOME", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	t.Setenv("FABD_SOCKET", "")
	t.Setenv("FABD_TOKEN_FILE", "")
	return Bind(placeRoot(t, gateway))
}

func TestPlaceDoorDialsSettingsHostNotStaleLiteral(t *testing.T) {
	// A live listener picks the port, so the assertion names a port some socket is actually on, as gen3's does.
	live, err := net.Listen("tcp", "127.0.0.1:0")
	if err != nil {
		t.Fatal(err)
	}
	defer live.Close()
	port := live.Addr().(*net.TCPAddr).Port

	b, err := bound(t,
		map[string]any{"host": gone, "port": 8724, "fabd_place": true},
		map[string]any{"fabd_node.front_host": "127.0.0.1", "fabd_node.gateway_port": port},
	)
	if err != nil {
		t.Fatalf("Bind(place): %v", err)
	}
	if b.Gateway == nil {
		t.Fatal("Bind(place): no gateway")
	}
	if b.Gateway.Host != "127.0.0.1" {
		t.Fatalf("host = %q, want the settings' 127.0.0.1, not the stale literal %q", b.Gateway.Host, gone)
	}
	if want := port; b.Gateway.Port != itoa(want) {
		t.Fatalf("port = %q, want the settings' %d", b.Gateway.Port, want)
	}
	if len(b.Gateway.Hosts) != 0 {
		t.Fatalf("hosts = %v, want none (a place door names no list)", b.Gateway.Hosts)
	}
	argv := sshArgv(b.Gateway, "")
	if !strings.HasSuffix(argv[len(argv)-1], "@127.0.0.1") {
		t.Fatalf("ssh argv target = %q, want ...@127.0.0.1", argv[len(argv)-1])
	}
	if got := argv[indexOf(argv, "-p")+1]; got != itoa(port) {
		t.Fatalf("-p = %q, want %d", got, port)
	}
}

func TestPlaceDoorNoFrontHostIsTheNodeFabdRunsOn(t *testing.T) {
	b, err := bound(t,
		map[string]any{"fabd_place": true},
		map[string]any{"fabd_node.front_host": "", "fabd_node.host": "127.0.0.1", "fabd_node.gateway_port": 2222},
	)
	if err != nil {
		t.Fatalf("Bind(place, node): %v", err)
	}
	if (b.Gateway.Host != "127.0.0.1") || b.Gateway.Port != "2222" {
		t.Fatalf("host/port = %q/%q, want 127.0.0.1/2222 (front_host empty -> node host)", b.Gateway.Host, b.Gateway.Port)
	}
}

func TestPlaceDoorPortDefaultIsTheNamedSetting(t *testing.T) {
	b, err := bound(t,
		map[string]any{"fabd_place": true},
		map[string]any{"fabd_node.front_host": "hubbox"},
	)
	if err != nil {
		t.Fatalf("Bind(place, default port): %v", err)
	}
	if b.Gateway.Host != "hubbox" || b.Gateway.Port != "8724" {
		t.Fatalf("host/port = %q/%q, want hubbox/8724 (the catalog default)", b.Gateway.Host, b.Gateway.Port)
	}
}

func TestPlaceDoorNoHostAnywhereRefusesNamingBothSettings(t *testing.T) {
	_, err := bound(t,
		map[string]any{"host": gone, "fabd_place": true},
		map[string]any{"fabd_node.front_host": "", "fabd_node.host": ""},
	)
	if err == nil {
		t.Fatal("Bind(place, no host) = nil error, want a refusal naming both settings")
	}
	if !strings.Contains(err.Error(), "fabd_node.front_host") || !strings.Contains(err.Error(), "fabd_node.host") {
		t.Fatalf("refusal = %q, want it to name fabd_node.front_host and fabd_node.host", err)
	}
}

func TestPlaceDoorKeepsItsOwnAddressWithoutTheMark(t *testing.T) {
	b, err := bound(t,
		map[string]any{"host": gone, "port": 8724},
		map[string]any{"fabd_node.front_host": "127.0.0.1"},
	)
	if err != nil {
		t.Fatalf("Bind(plain): %v", err)
	}
	if b.Gateway.Host != gone || b.Gateway.Port != "8724" {
		t.Fatalf("host/port = %q/%q, want the door's own %s/8724 (no fabd_place mark)", b.Gateway.Host, b.Gateway.Port, gone)
	}
}

func TestSSHArgvOptionSeparatorAndBindRejectsLeadingDash(t *testing.T) {
	argv := sshArgv(&Door{User: "u", Host: "127.0.0.1", Port: "22", Identity: "id", KnownHosts: "kh", Alias: "a"}, "")
	if len(argv) < 2 || argv[len(argv)-2] != "--" || argv[len(argv)-1] != "u@127.0.0.1" {
		t.Fatalf("sshArgv missing -- before destination: %v", argv)
	}
	if _, err := bound(t, map[string]any{"user": "-oProxyCommand=bad", "host": "127.0.0.1"}, nil); err == nil {
		t.Fatal("Bind accepted leading-dash gateway user")
	}
	if _, err := bound(t, map[string]any{"user": "u", "host": "-oProxyCommand=bad"}, nil); err == nil {
		t.Fatal("Bind accepted leading-dash gateway host")
	}
}

func itoa(n int) string { b, _ := json.Marshal(n); return string(b) }

func indexOf(xs []string, want string) int {
	for i, x := range xs {
		if x == want {
			return i
		}
	}
	return -1
}
