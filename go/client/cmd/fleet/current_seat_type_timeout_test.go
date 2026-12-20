package main

import (
	"os"
	"path/filepath"
	"testing"
	"time"
)

func TestSeatTypeKeepsRoutedTimeoutAndIsWrite(t *testing.T) {
	if _, ok := routeHandlers["fleet seat type"]; !ok {
		t.Fatal(`routeHandlers missing "fleet seat type"`)
	}

	dir := t.TempDir()
	// Mirror the shipped go/kept-client/routes-client.json entries for fleet seat type.
	routesClient := `{"domains":{"seats":{"prefix":"fleet seat","reads":["fleet seat list"],"subcommands":true,"writer":"new","written_by":["fleet seat succeed","fleet seat agent-mint","fleet seat type"]}},"routes":{"fleet seat":"new","fleet seat list":"new","fleet seat type":"new"},"services":{"fleetd":{"product":"fleet","socket":"fleetd-front/run/fleetd.sock","timeout_ms":2000,"verb_timeout_ms":{"fleet seat type":120000}}}}`
	if err := os.WriteFile(filepath.Join(dir, routesProjection), []byte(routesClient), 0o600); err != nil {
		t.Fatal(err)
	}
	table, err := readRoutes(dir)
	if err != nil {
		t.Fatalf("readRoutes: %v", err)
	}

	args := []string{"seat", "type", "peer", "--text", "hi"}
	verb, route := table.route("fleet", args)
	if verb != "fleet seat type" || route != routeNew {
		t.Fatalf("table.route(fleet seat type) = (%q, %q), want (\"fleet seat type\", %q)", verb, route, routeNew)
	}
	_, domain := table.domainOf("fleet", args)
	if idempotent(verb, domain) {
		t.Fatal("fleet seat type classified idempotent=true; must be a write (no transport-drop replay)")
	}

	routed := table.Services["fleetd"].timeoutFor(verb, nil)
	if routed < 110*time.Second {
		t.Fatalf("fleet seat type routed timeout = %v, want room over the 100 s budget", routed)
	}
	if got := cliTimeout(0, routed); got != routed {
		t.Errorf("cliTimeout(0, %v) = %v, want %v", routed, got, routed)
	}
	if got := cliTimeout(0, 2*time.Second); got != cliCallTimeout {
		t.Errorf("cliTimeout(0, 2s) = %v, want default floor %v", got, cliCallTimeout)
	}
	if got := cliTimeout(5000, routed); got != 5*time.Second {
		t.Errorf("cliTimeout(5000, %v) = %v, want explicit --timeout 5s", routed, got)
	}
}
