package main

import (
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
)

// Synthetic public material only. The target public key is an input, never a
// file containing the target's private key; --key-file authenticates the caller.
const grantPublic = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"

// Unix sockets must stay below sun_path's limit even under Fab's long TMPDIR.
func grantState(t *testing.T) string {
	t.Helper()
	state, err := os.MkdirTemp("", "ig-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(state) })
	return state
}

func grantArgs() []string {
	return []string{"--name", "existing-seat", "--public-key", grantPublic,
		"--capabilities", "tool_secrets.use,tool_secrets.put", "--key", "grant-request"}
}

func checkGrantRequest(t *testing.T, req map[string]any) {
	t.Helper()
	want := map[string]any{
		"op": "identity.grant", "name": "existing-seat", "public_key": grantPublic,
		"capabilities": []any{"tool_secrets.use", "tool_secrets.put"}, "key": "grant-request",
	}
	// A real caller proof must accompany exactly the four grant fields. Do not
	// print the proof or even synthetic key material in assertion failures.
	auth, ok := req["auth"].(map[string]any)
	if !ok || auth["key"] != "335840a9ca2a7a62bcfb83e3df15933c7e091c2dfd9083c26d93a8c468058b9a" || auth["sig"] == "" {
		t.Fatal("grant request is missing caller authentication")
	}
	fields := make(map[string]any)
	for k, v := range req {
		if k != "auth" {
			fields[k] = v
		}
	}
	if !reflect.DeepEqual(fields, want) {
		t.Fatal("grant operation or exact name/public_key/capabilities/key fields differ")
	}
}

func TestIdentityGrantFlatCommandSendsExactAuthenticatedFields(t *testing.T) {
	if !isDomainVerb("identity-grant") {
		t.Fatal("identity-grant is not a native domain verb")
	}
	state := grantState(t)
	caller := seatKey(t, state)
	socket, captured, stop := fakeFleetdAuth(t, state)
	defer stop()
	// The explicit caller file wins over a missing environment default.
	t.Setenv("FLEETD_KEY_FILE", filepath.Join(state, "missing.json"))
	args := append([]string{"identity-grant", "--sock", socket, "--key-file", caller}, grantArgs()...)
	out, stderr, code := runCLI(t, "", args...)
	if code != 0 || stderr != "" || out != "{\"echo\":true}\n" {
		t.Fatalf("flat grant failed: code=%d; expected only the synthetic response", code)
	}
	hello, req := captured.snapshot()
	if hello != nil {
		t.Fatal("grant put authentication in hello extensions")
	}
	checkGrantRequest(t, req)
}

func TestIdentityGrantPublicRouteUsesShippedNativeWriter(t *testing.T) {
	shipped := shippedTable(t)
	if shipped.Routes["fleet identity grant"] != routeNew {
		t.Fatal("shipped grant route is not native")
	}
	_, domain := shipped.domainOf("fleet", []string{"identity", "grant"})
	if domain.Writer != routeNew || domain.Prefix != "fleet identity grant" {
		t.Fatal("grant has no native writer domain of its own")
	}
	// Reuse the shipped catalog itself: a fixture-only route cannot prove the
	// user-facing spelling is reachable in the artifact we ship.
	table := movedTable()
	table["routes"], table["domains"] = shipped.Routes, shipped.Domains
	estate, entry := plantPair(t, buildClient(t), table)
	// plantPair normally derives a fixture projection from that table. Consume
	// the checked-in dispatch bytes instead: the source route alone previously
	// passed this test while the projection real callers read was stale.
	projection, err := os.ReadFile(filepath.Join(testdir.Dir(t), routesProjection))
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(estate, "releases", testNew, routesProjection), projection, 0o644); err != nil {
		t.Fatal(err)
	}
	state := grantState(t)
	socket, captured, stop := fakeFleetdAuth(t, state)
	defer stop()
	args := append([]string{"identity", "grant", "--sock", socket, "--key-file", writeSeatKey(t)}, grantArgs()...)
	out, stderr, code := runEntry(t, state, entry, nil, args...)
	if code != 0 || stderr != "" || out != "{\"echo\":true}\n" {
		t.Fatalf("public grant failed: code=%d; expected only the synthetic response", code)
	}
	_, req := captured.snapshot()
	checkGrantRequest(t, req)

	// A transport failure is a refusal, never a retry through the old identity
	// command or an enrollment under a different operation.
	args[3] = filepath.Join(state, "absent.sock")
	out, stderr, code = runEntry(t, state, entry, nil, args...)
	if code != 2 || out != "" || stderr == "" || strings.Contains(stderr, "old ") {
		t.Fatalf("grant transport failure was not refused natively: code=%d", code)
	}
}

func TestIdentityGrantScopedSettingsSendsAuthenticatedProjectWithoutTargetKeyFile(t *testing.T) {
	state := grantState(t)
	caller := seatKey(t, state)
	socket, captured, stop := fakeFleetdAuth(t, state)
	defer stop()
	args := []string{"identity-grant", "--sock", socket, "--key-file", caller,
		"--name", "existing-seat", "--public-key", grantPublic, "--capabilities", "settings.scoped_set",
		"--project", "alpha", "--key", "scoped-grant"}
	out, stderr, rc := runCLI(t, "", args...)
	if rc != 0 || stderr != "" || out != "{\"echo\":true}\n" {
		t.Fatalf("scoped grant failed: code=%d", rc)
	}
	_, req := captured.snapshot()
	auth, ok := req["auth"].(map[string]any)
	if !ok || auth["sig"] == "" || req["op"] != "identity.grant" || req["project"] != "alpha" ||
		req["name"] != "existing-seat" || req["public_key"] != grantPublic ||
		!reflect.DeepEqual(req["capabilities"], []any{"settings.scoped_set"}) || req["key"] != "scoped-grant" {
		t.Fatal("scoped grant did not send exact authenticated protocol fields")
	}
	if strings.Contains(out+stderr, grantPublic) || strings.Contains(out+stderr, "seed") {
		t.Fatal("grant printed key material")
	}
}

func TestIdentityGrantScopedSettingsRejectsMissingForgedOrMixedScopeLocally(t *testing.T) {
	base := []string{"identity-grant", "--name", "existing-seat", "--public-key", grantPublic, "--key", "scope"}
	for _, extra := range [][]string{
		{"--capabilities", "settings.scoped_set"},
		{"--capabilities", "settings.scoped_set", "--project", "../alpha"},
		{"--capabilities", "settings.scoped_set,settings.set", "--project", "alpha"},
		{"--capabilities", "tool_secrets.use", "--project", "alpha"},
	} {
		out, stderr, rc := runCLI(t, "", append(append([]string{}, base...), extra...)...)
		if rc != 2 || out != "" || !strings.Contains(stderr, "plain --project") || strings.Contains(stderr, "no seat key") {
			t.Fatalf("invalid scoped grant reached transport: code=%d", rc)
		}
	}
}

func TestIdentityGrantRefusesWrongOrMissingArgumentsBeforeTransport(t *testing.T) {
	valid := grantArgs()
	cases := []struct {
		name    string
		args    []string
		message string
	}{
		{"unknown flag", append(append([]string{}, valid...), "--role", "integrator"), "flag provided but not defined"},
		{"stray positional", append(append([]string{}, valid...), "extra"), "usage:"},
		{"missing flag value", append(append([]string{}, valid...), "--capabilities"), "flag needs an argument"},
	}
	for i := 0; i < len(valid); i += 2 {
		without := append(append([]string{}, valid[:i]...), valid[i+2:]...)
		cases = append(cases, struct {
			name    string
			args    []string
			message string
		}{"missing " + valid[i], without, "usage:"})
		empty := append([]string{}, valid...)
		empty[i+1] = ""
		cases = append(cases, struct {
			name    string
			args    []string
			message string
		}{"empty " + valid[i], empty, "usage:"})
	}
	table := movedTable()
	table["routes"].(map[string]string)["fleet identity grant"] = routeNew
	_, entry := plantPair(t, buildClient(t), table)
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			for _, command := range [][]string{{"identity-grant"}, {"identity", "grant"}} {
				var out, stderr string
				var code int
				if len(command) == 1 {
					out, stderr, code = runCLI(t, "", append(command, tc.args...)...)
				} else {
					out, stderr, code = runEntry(t, t.TempDir(), entry, nil, append(command, tc.args...)...)
				}
				if code != 2 || out != "" || !strings.Contains(stderr, tc.message) || strings.Contains(stderr, "no seat key") {
					t.Fatalf("invalid grant was not a local usage refusal: code=%d", code)
				}
			}
		})
	}
}
