package main

import (
	"io"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// danger: refusal: a truncated settings file must not strand routed clients when the front starts on its default socket.
func TestFrontSocketMalformedSettingsUsesTable(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	t.Setenv("FAB_HOME", home)
	t.Setenv("FLEET_HOME", home)
	t.Setenv("MELD_HOME", "")
	t.Setenv("FLEETD_SOCK", "")
	global := filepath.Join(home, "_global")
	if err := os.MkdirAll(global, 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(global, "settings.json"), []byte(`{"front.socket_dir":"/ignored",`), 0o600); err != nil {
		t.Fatal(err)
	}
	table := &routeTable{Services: map[string]routeService{
		"fleetd": {Product: "fleet", Socket: "custom/front.sock"},
	}}
	got, err := table.frontSocket()
	if want := filepath.Join(global, "custom/front.sock"); err != nil || got != want {
		t.Fatalf("frontSocket with malformed settings = %q, %v; want %q", got, err, want)
	}
}

// frontSocket is the one spelling of "the fleet service's socket this release's table names": the routed dispatch, the
// `fab settings` front hand-off and the owner-page link all ask it. This pins the answer and each failure half, so a
// caller that folded onto it cannot drift from the others.
func TestFrontSocketIsTheTablesFleetServiceUnderTheGlobalDir(t *testing.T) {
	home := t.TempDir()
	t.Setenv("FLEETD_SOCK", "")
	t.Setenv("FLEET_HOME", home)
	t.Setenv("MELD_HOME", "")
	global := filepath.Join(home, "_global")

	table := &routeTable{Services: map[string]routeService{
		"fleetd": {Product: "fleet", Socket: "fleetd-front/run/fleetd.sock", Timeout: 200},
	}}
	got, err := table.frontSocket()
	if err != nil {
		t.Fatalf("a table naming the fleet service: %v", err)
	}
	if want := filepath.Join(global, "fleetd-front", "run", "fleetd.sock"); got != want {
		t.Fatalf("front socket %q, want %q", got, want)
	}

	if err := os.MkdirAll(global, 0o700); err != nil {
		t.Fatal(err)
	}
	sockDir := filepath.Join(home, "runtime-sock")
	if err := os.WriteFile(filepath.Join(global, "settings.json"), []byte(`{"front.socket_dir":"`+sockDir+`"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	gotOverride, err := table.frontSocket()
	if err != nil {
		t.Fatalf("frontSocket with front.socket_dir: %v", err)
	}
	if want := filepath.Join(sockDir, "fleetd.sock"); gotOverride != want {
		t.Fatalf("front socket override %q, want %q", gotOverride, want)
	}
	if err := os.WriteFile(filepath.Join(global, "settings.json"), []byte(`{"front.socket_dir":"rel/bad"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	if _, err := table.frontSocket(); err == nil {
		t.Fatal("relative front.socket_dir must fail closed")
	}
	_ = os.Remove(filepath.Join(global, "settings.json"))

	// FLEETD_SOCK overrides settings and default.
	envSock := filepath.Join(sockDir, "fleetd-seat.sock")
	t.Setenv("FLEETD_SOCK", envSock)
	if gotEnv, err := table.frontSocket(); err != nil || gotEnv != envSock {
		t.Fatalf("frontSocket with FLEETD_SOCK = %q, %v; want %q", gotEnv, err, envSock)
	}
	t.Setenv("FLEETD_SOCK", "")

	// No fleet service: the error names the table, never a silent fallthrough to the home's default socket.
	if _, err := (&routeTable{}).frontSocket(); err == nil {
		t.Fatal("a table naming no fleet service answered a socket")
	}
	// A fleet service with no socket is the same refusal: the home's default is the old release's resident.
	empty := &routeTable{Services: map[string]routeService{"fleetd": {Product: "fleet"}}}
	if _, err := empty.frontSocket(); err == nil {
		t.Fatal("a fleet service with no socket answered a socket")
	}
}

// The three callers that used to spell this resolution themselves now ask frontSocket, so a table with no fleet service
// refuses in each of them rather than dialling the home's default. The owner-page link is the one that reads it without a
// dial, so it is the cheapest to drive.
func TestOwnerSeatURLRefusesATableWithNoFleetService(t *testing.T) {
	t.Setenv("FLEETD_SOCK", "")
	os.Unsetenv("FLEETD_SOCK")
	if _, err := ownerSeatURL(&routeTable{}, nil); err == nil {
		t.Fatal("ownerSeatURL answered a link for a table naming no fleet service")
	}
}

// danger: refusal: isolated OS users cannot read the server's 0700 pieces/off.json (EACCES) — silence stderr noise
// on permission denied while still warning loudly on corrupt JSON so broken operator state is never hidden.
func TestPiecesOffPermissionDeniedSilencesStderrWhileCorruptWarns(t *testing.T) {
	if os.Geteuid() == 0 {
		t.Skip("root bypasses 0000 file mode")
	}
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	t.Setenv("MELD_HOME", "")
	piecesDir := filepath.Join(home, "_global", "pieces")
	if err := os.MkdirAll(piecesDir, 0o700); err != nil {
		t.Fatal(err)
	}
	offPath := filepath.Join(piecesDir, "off.json")
	if err := os.WriteFile(offPath, []byte(`{}`), 0o000); err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.Chmod(offPath, 0o600) })

	capture := func() string {
		r, w, err := os.Pipe()
		if err != nil {
			t.Fatal(err)
		}
		orig := os.Stderr
		os.Stderr = w
		piece, run := uninstalled(home, "fleet", []string{"chat", "read"})
		_ = w.Close()
		os.Stderr = orig
		out, _ := io.ReadAll(r)
		_ = r.Close()
		if piece != "" || run != "" {
			t.Fatalf("uninstalled returned (%q, %q), want empty", piece, run)
		}
		return string(out)
	}

	if got := capture(); got != "" {
		t.Fatalf("EACCES on pieces/off.json must not print stderr noise, got %q", got)
	}
	if err := os.Chmod(offPath, 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(offPath, []byte(`{not-json`), 0o600); err != nil {
		t.Fatal(err)
	}
	if got := capture(); !strings.Contains(got, "pieces/off.json does not read") {
		t.Fatalf("corrupt pieces/off.json must still warn on stderr, got %q", got)
	}
}
