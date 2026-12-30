package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/fabd"
)

func TestFreshInstallClientErrorsNameRealCommands(t *testing.T) {
	dead := []string{"scripts/fabd_enroll.py", "scripts/unit_identity.py", "scripts/move_seat.py", "scripts/deploy.py"}
	check := func(label, msg string) {
		t.Helper()
		if msg == "" {
			t.Fatalf("%s: expected non-empty diagnostic", label)
		}
		for _, s := range dead {
			if strings.Contains(msg, s) {
				t.Errorf("%s must not name non-shipping %q: %s", label, s, msg)
			}
		}
	}

	// 1. unitKey mismatch names fleetc identity-revoke + fleet unit enrol.
	dir := t.TempDir()
	key := filepath.Join(dir, "u.json")
	if err := os.WriteFile(key, []byte("{}"), 0o600); err != nil {
		t.Fatal(err)
	}
	rec := filepath.Join(dir, "unit-identities.json")
	if err := os.WriteFile(rec, []byte(`{"units":{"fleet-gc.service":{"name":"fleet-gc.service","key":"`+key+`"}}}`), 0o600); err != nil {
		t.Fatal(err)
	}
	cg := "0::/user.slice/user@1000.service/app.slice/fleet-gc.service\n"
	_, _, why := unitKey(cg, rec, func(k string) string {
		if k == "FLEET_CHAT_NAME" {
			return "other-seat"
		}
		return ""
	})
	check("unitKey mismatch", why)
	if !strings.Contains(why, "fleet unit enrol fleet-gc.service --name other-seat --apply") {
		t.Errorf("unitKey mismatch must name fleet unit enrol: %s", why)
	}

	// 2. placeKey unit with FLEET_CHAT_NAME names fleet unit enrol.
	_, _, whyPlace := placeKey(cg, dir, func(k string) string {
		if k == "FLEET_CHAT_NAME" {
			return "other-seat"
		}
		return ""
	})
	check("placeKey unit", whyPlace)
	if !strings.Contains(whyPlace, "fleet unit enrol fleet-gc.service --name fleet-gc.service --apply") {
		t.Errorf("placeKey unit must name fleet unit enrol: %s", whyPlace)
	}

	tree := filepath.Join(dir, "rel")
	fab := filepath.Join(dir, "fab")
	if err := os.MkdirAll(filepath.Join(tree, "fleetd"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.MkdirAll(fab, 0o755); err != nil {
		t.Fatal(err)
	}
	defs := `{"keys":{"fabd.route":{"type":"choice","default":"test","choices":["test","land"]},"fabd.client_root":{"type":"text","default":""},"fabd.box_client_root":{"type":"text","default":""}}}`
	if err := os.WriteFile(filepath.Join(tree, "fleetd", "fab-defaults.json"), []byte(defs), 0o600); err != nil {
		t.Fatal(err)
	}
	s := &fabd.RouteState{
		Tree:     tree,
		FabHome:  fab,
		Registry: filepath.Join(dir, "registry.json"),
	}
	_, _, refused, err := s.Resolve("proj-a", false)
	if err != nil {
		t.Fatal(err)
	}
	check("RouteState.Resolve", refused)
	if !strings.Contains(refused, "fabd client-init") {
		t.Errorf("RouteState.Resolve must name fabd client-init: %s", refused)
	}

	book := s.ResolveBind([]string{"book", "list"}, func(string) string { return "" })
	check("ResolveBind book", book.Refusal)
	if book.ExitCode != 2 {
		t.Errorf("ResolveBind book exit = %d, want 2", book.ExitCode)
	}
	if !strings.Contains(book.Refusal, "fabd client-init") || !strings.Contains(book.Refusal, "fabd admin") {
		t.Errorf("ResolveBind book must name fabd client-init and fabd admin: %s", book.Refusal)
	}

	// 5. computeBoxBook (cmd/fleet/computeroute.go) prints the same refusal: the child exits 2 with it on stderr.
	//    The release is the catalog tree above; the homes are empty, so the box root holds no fabd-client.json.
	childEnv := []string{
		"FAB_HOME=" + fab, "FLEET_HOME=" + dir, "HOME=" + dir,
		"FABD_CLIENT_ROOT=", "FABD_SOCKET=", "FABD_TOKEN_FILE=", "FABD_PROJECT=", "FABD_REPO=",
	}
	out, code := serveChild(t, tree, childEnv, "book", "list")
	check("computeBoxBook book", out)
	if code != 2 {
		t.Errorf("computeBoxBook book exit = %d, want 2: %s", code, out)
	}
	if !strings.Contains(out, "fabd client-init") || !strings.Contains(out, "fabd admin") {
		t.Errorf("computeBoxBook book must name fabd client-init and fabd admin: %s", out)
	}
}
