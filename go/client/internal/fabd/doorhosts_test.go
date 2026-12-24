package fabd

import (
	"encoding/json"
	"errors"
	"fmt"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

// doorFixture is a two-address door on a fixture key, its remembered address cleared after the test.
func doorFixture(t *testing.T, port string, hosts ...string) *Door {
	t.Helper()
	identity := filepath.Join(t.TempDir(), "id")
	key := fmt.Sprintf("ssh-ed25519 AAAAdoorhosts%d fixture\n", time.Now().UnixNano())
	if err := os.WriteFile(identity+".pub", []byte(key), 0o600); err != nil {
		t.Fatal(err)
	}
	door := &Door{Host: hosts[0], Hosts: hosts, Port: port, User: "u", Identity: identity,
		DoorProbeS: shippedDoorProbeS, DoorRememberS: shippedDoorRememberS}
	t.Cleanup(func() { forgetHost(door) })
	return door
}

func TestDoorShippedDefaultsMatchDefaultsJSON(t *testing.T) {
	data, err := os.ReadFile(filepath.Join("..", "..", "..", "fabd", "defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	var doc struct {
		Service map[string]any `json:"service"`
	}
	if err := json.Unmarshal(data, &doc); err != nil {
		t.Fatal(err)
	}
	if doc.Service["client.door_probe_s"] != float64(shippedDoorProbeS) || doc.Service["client.door_remember_s"] != float64(shippedDoorRememberS) {
		t.Fatalf("shipped door settings drifted: %v %v", doc.Service["client.door_probe_s"], doc.Service["client.door_remember_s"])
	}
}

func TestBindReadsHostsAndKeepsHostOnly(t *testing.T) {
	gw := map[string]any{"host": "192.0.2.1", "port": json.Number("8724"), "user": "u", "identity": "id", "known_hosts": "kh"}
	door, err := doorFromConf(gw, "/r")
	if err != nil || door.Host != "192.0.2.1" || door.Hosts != nil || door.DoorProbeS != 2 || door.DoorRememberS != 60 {
		t.Fatalf("host only: %+v %v", door, err)
	}
	gw["hosts"] = []any{"100.64.0.1", "192.0.2.1"}
	gw["door_probe_s"] = json.Number("5")
	door, err = doorFromConf(gw, "/r")
	if err != nil || door.Host != "100.64.0.1" || !reflect.DeepEqual(door.Hosts, []string{"100.64.0.1", "192.0.2.1"}) || door.DoorProbeS != 5 {
		t.Fatalf("hosts win: %+v %v", door, err)
	}
	for _, bad := range []any{[]any{}, []any{"-oProxyCommand=x"}, "100.64.0.1", []any{json.Number("1")}} {
		gw["hosts"] = bad
		if _, err := doorFromConf(gw, "/r"); err == nil {
			t.Fatalf("hosts %v was accepted", bad)
		}
	}
}

func TestTheAddressThatAnswersIsRemembered(t *testing.T) {
	door := doorFixture(t, "8724", "127.0.0.2", "127.0.0.1")
	refused := &Unreachable{Msg: "Connection refused", Unsent: true, Closed: true}
	if _, err := callHosts(&Binding{Gateway: door}, func(one *Binding) (int, error) {
		if one.Gateway.Host == "127.0.0.2" {
			return 0, refused
		}
		return 1, nil
	}); err != nil {
		t.Fatal(err)
	}
	if host, _ := pickHost(door, nil); host != "127.0.0.1" {
		t.Fatalf("remembered: %q", host)
	}
	// the held file is the one the Python client reads
	if data, err := os.ReadFile(heldPath(door)); err != nil || strings.TrimSpace(string(data)) != "127.0.0.1" {
		t.Fatalf("held file: %q %v", data, err)
	}
}

func TestPickHostNamesEveryAddressWhenNoneAnswers(t *testing.T) {
	door := doorFixture(t, "8724", "100.64.0.1", "192.0.2.1")
	_, err := pickHost(door, []lostHost{{host: "100.64.0.1", why: "whoami: banner"}, {host: "192.0.2.1", why: "Connection timed out"}})
	var un *Unreachable
	if !errors.As(err, &un) || !un.Unsent {
		t.Fatalf("not unsent Unreachable: %v", err)
	}
	for _, want := range []string{"port 8724", "100.64.0.1: whoami: banner", "192.0.2.1: Connection timed out"} {
		if !strings.Contains(un.Msg, want) {
			t.Fatalf("%q lacks %q", un.Msg, want)
		}
	}
}

func TestCallHostsFallsThroughOnlyBeforeTheRequest(t *testing.T) {
	door := doorFixture(t, "8724", "100.64.0.1", "192.0.2.1")
	b := &Binding{Gateway: door}
	var dialed []string
	reply, err := callHosts(b, func(one *Binding) (map[string]any, error) {
		dialed = append(dialed, one.Gateway.Host)
		if one.Gateway.Hosts != nil {
			t.Fatal("a dialed door names one address")
		}
		if one.Gateway.Host == "100.64.0.1" {
			return nil, &Unreachable{Msg: "whoami: no hello", Unsent: true}
		}
		return map[string]any{"ok": true}, nil
	})
	if err != nil || reply["ok"] != true || !reflect.DeepEqual(dialed, []string{"100.64.0.1", "192.0.2.1"}) {
		t.Fatalf("fallback: %v %v %v", reply, err, dialed)
	}
	if heldHost(door) != "192.0.2.1" {
		t.Fatalf("the winner is not remembered: %q", heldHost(door))
	}
	dialed = nil
	_, err = callHosts(b, func(one *Binding) (map[string]any, error) {
		dialed = append(dialed, one.Gateway.Host)
		return nil, &Unreachable{Msg: "job.submit: closed"}
	})
	if err == nil || !reflect.DeepEqual(dialed, []string{"192.0.2.1"}) || heldHost(door) != "" {
		t.Fatalf("a sent request went down another address or stayed remembered: %v %v %q", err, dialed, heldHost(door))
	}
}
