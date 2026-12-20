package main

import (
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func TestCurrentConsoleDoor(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("FLEETD_SOCK", filepath.Join(dir, "fleetd.sock"))
	state := filepath.Join(dir, "ownerweb.json")
	if err := os.WriteFile(state, []byte(`{"host":"Desk.ONE.localhost","port":42111,"console_port":42333,"bootstrap_token":"fixture"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if link, err := ownerDoorURL(&routeTable{}); err != nil || link != "http://desk.one.localhost:42111/auth?token=fixture" {
		t.Fatalf("wrong door name, port or sign-in path: %v", err)
	}
	if link, err := ownerSeatURL(&routeTable{}, nil); err != nil || link != "http://desk.one.localhost:42111/" {
		t.Fatalf("wrong handoff: %v", err)
	}
	for _, bad := range []string{"", "localhost", ".localhost", "remote.example", "self.local", "user@example.invalid", "bad@.localhost", "a..localhost", "-a.localhost", "a-.localhost", "a/b.localhost", "a\\b.localhost", "a%20b.localhost", "a\nb.localhost", "K.localhost", strings.Repeat("a", 64) + ".localhost", strings.Repeat("desk.", 50) + "localhost"} {
		if ownerLoopbackHost(bad) != "127.0.0.1" {
			t.Errorf("accepted %q", bad)
		}
	}
}

func TestCurrentInstallConsoleURL(t *testing.T) {
	global := t.TempDir()
	for _, tc := range []struct{ hostname, settings, want string }{
		{"--Lab_42-.domain", `{}`, "http://fleet-lab42.localhost:7433/"},
		{"__", `{}`, "http://fleet-host.localhost:7433/"},
		{"Host.net", `{"console.host_name":" Desk.{hostname}.LOCALHOST ","console.port":8091}`, "http://desk.host.localhost:8091/"},
		{"host", `{"console.host_name":""}`, "http://127.0.0.1:7433/"},
		{"host", `{"console.host_name":"","web.bind":"::1"}`, "http://[::1]:7433/"},
		{"host", `{"console.host_name":"elsewhere.invalid"}`, "http://127.0.0.1:7433/"},
		{"host", `{"console.enabled":false}`, ""},
		{"host", `{"console.port":0}`, ""},
	} {
		if err := os.WriteFile(filepath.Join(global, "settings.json"), []byte(tc.settings), 0o600); err != nil {
			t.Fatal(err)
		}
		if got := installConsoleURL(global, tc.hostname); got != tc.want {
			t.Errorf("%s: got %q, want %q", tc.settings, got, tc.want)
		}
	}
	if err := os.WriteFile(filepath.Join(global, "settings.json"), []byte(`{"console.port":0}`), 0o600); err != nil {
		t.Fatal(err)
	}
	run := filepath.Join(global, "fleetd-front", "run")
	if err := os.MkdirAll(run, 0o700); err != nil {
		t.Fatal(err)
	}
	state := fmt.Sprintf(`{"host":"box.localhost","port":42111,"console_port":42333,"pid":%d}`, os.Getpid())
	if err := os.WriteFile(filepath.Join(run, "ownerweb.json"), []byte(state), 0o600); err != nil {
		t.Fatal(err)
	}
	if got := installConsoleURL(global, "host"); got != "http://box.localhost:42333/" {
		t.Fatalf("bound console: %q", got)
	}
}
