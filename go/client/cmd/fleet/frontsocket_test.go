package main

import (
	"os"
	"path/filepath"
	"testing"
)

// frontSocket is the one spelling of "the fleet service's socket this release's table names": the routed dispatch, the
// `fab settings` front hand-off and the owner-page link all ask it. This pins the answer and each failure half, so a
// caller that folded onto it cannot drift from the others.
func TestFrontSocketIsTheTablesFleetServiceUnderTheGlobalDir(t *testing.T) {
	home := t.TempDir()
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
