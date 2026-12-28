package main

import (
	"encoding/json"
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/ownkey"
)

const (
	startedUnit = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/run-p7-i8.service\n"
	movedUnit   = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-tools.slice/" +
		"agents-tools-fleet\\x2descape\\x2drun\\x2dp7\\x2di8.slice/fleet-escape-run-p7-i8.scope\n"
	movedEscapedUnit = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-tools.slice/" +
		"fleet-escape-run-foo\\x2dbar.scope\n"
	movedCallUnderSlice = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-tools.slice/" +
		"agents-tools-fleet\\x2descape\\x2drun\\x2dp7\\x2di8.slice/fleet-call-1-1.scope\n"
	movedSubCgroup = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-tools.slice/" +
		"fleet-escape-run-p7-i8.scope/sub\n"
)

var movedLongUnit = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-tools.slice/" +
	"fleet-escape-run-" + strings.Repeat("a", 195) + ".scope\n"

type movedCase struct {
	name   string
	cgroup string
}

func movedCases() []movedCase {
	return []movedCase{
		{"moved_unit", movedUnit},
		{"escaped_scope", movedEscapedUnit},
		{"long_scope", movedLongUnit},
		{"call_under_escaped_slice", movedCallUnderSlice},
		{"delegated_sub_cgroup", movedSubCgroup},
	}
}

// The guard had moved it into a scope 65 ms after its start, so it no longer read as a unit. The same unit, before
// the move and after it, proves as no one.
func TestAUnitTheGuardMovedNeverTakesASeatKeyByName(t *testing.T) {
	home := t.TempDir()
	global := filepath.Join(home, "_global")
	if err := os.MkdirAll(filepath.Join(global, ownkey.KeyDir), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(keyOf(global, "muse"), []byte("{}"), 0o600); err != nil {
		t.Fatal(err)
	}
	cgroup := filepath.Join(home, "cgroup")
	old := selfCgroup
	selfCgroup = cgroup
	defer func() { selfCgroup = old }()
	t.Run("started_unit", func(t *testing.T) {
		t.Setenv("FLEET_HOME", home)
		t.Setenv("FLEET_CHAT_NAME", "muse")
		t.Setenv("FLEETD_KEY_FILE", "")
		if err := os.WriteFile(cgroup, []byte(startedUnit), 0o600); err != nil {
			t.Fatal(err)
		}
		unitIdentity()
		seatIdentity()
		if got := os.Getenv("FLEETD_KEY_FILE"); got != "" {
			t.Errorf("a keyless unit in %q proves with %q", strings.TrimSpace(startedUnit), got)
		}
	})
	for _, tc := range movedCases() {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("FLEET_HOME", home)
			t.Setenv("FLEET_CHAT_NAME", "muse")
			t.Setenv("FLEETD_KEY_FILE", "")
			if err := os.WriteFile(cgroup, []byte(tc.cgroup), 0o600); err != nil {
				t.Fatal(err)
			}
			unitIdentity()
			seatIdentity()
			if got := os.Getenv("FLEETD_KEY_FILE"); got != "" {
				t.Errorf("a keyless unit in %q proves with %q", strings.TrimSpace(tc.cgroup), got)
			}
			if key, _, why := placeKey(tc.cgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": "muse"})); key != "" || !strings.Contains(why, "proves no seat") {
				t.Errorf("placeKey(%q): key=%q why=%q", strings.TrimSpace(tc.cgroup), key, why)
			}
		})
	}
}

// The .service of a unit that made cgroups of its own stands above the process, not beside its name: the unit is still a unit, so
// it proves as its enrolled identity or as no one, and never as the owner.
func TestAUnitsOwnSubCgroupIsStillTheUnit(t *testing.T) {
	const unit = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/box.service"
	const enrolled = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-tools.slice/nightly.service"
	home := t.TempDir()
	global := filepath.Join(home, "_global")
	if err := os.MkdirAll(filepath.Join(global, ownkey.KeyDir), 0o700); err != nil {
		t.Fatal(err)
	}
	for _, name := range []string{"muse", "nightly"} {
		if err := os.WriteFile(keyOf(global, name), []byte("{}"), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	raw, err := json.Marshal(map[string]any{"units": map[string]any{
		"nightly.service": map[string]string{"name": "nightly", "key": keyOf(global, "nightly")}}})
	if err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(global, unitIdentities), raw, 0o600); err != nil {
		t.Fatal(err)
	}
	cgroup := filepath.Join(home, "cgroup")
	old := selfCgroup
	selfCgroup = cgroup
	defer func() { selfCgroup = old }()
	ownerGlobal, root := ownerRig(t)
	for _, tc := range []struct{ name, cgroup, declared, want string }{
		{"sub_cgroup", unit + "/payload", "muse", ""},
		{"deep_sub_cgroup", unit + "/a/b/c", "muse", ""},
		{"scope_in_it", unit + "/payload.scope", "muse", ""},
		{"call_scope_in_it", unit + "/agents-muse.slice/fleet-call-1-1.scope", "muse", ""},
		{"manager_name_in_it", unit + "/user@1000.service/run-p1-i2.scope", "muse", ""},
		{"another_units_name_in_it", unit + "/nightly.service", "", ""},
		{"system_unit", "0::/system.slice/box.service/payload", "muse", ""},
		{"enrolled", enrolled, "", keyOf(global, "nightly")},
		{"enrolled_sub_cgroup", enrolled + "/payload", "", keyOf(global, "nightly")},
		{"enrolled_sub_cgroup_its_own_name", enrolled + "/payload", "nightly", keyOf(global, "nightly")},
		{"enrolled_sub_cgroup_a_seats_name", enrolled + "/payload", "muse", ""},
	} {
		t.Run(tc.name, func(t *testing.T) {
			t.Setenv("FLEET_HOME", home)
			t.Setenv("FLEET_CHAT_NAME", tc.declared)
			t.Setenv("FLEETD_KEY_FILE", "")
			t.Setenv("FLEET_KEY_SOURCE", "")
			t.Setenv("FLEET_CELL_PROFILE", "")
			if err := os.WriteFile(cgroup, []byte(tc.cgroup+"\n"), 0o600); err != nil {
				t.Fatal(err)
			}
			unitIdentity()
			seatIdentity()
			if got := os.Getenv("FLEETD_KEY_FILE"); got != tc.want {
				t.Errorf("%q declaring %q proves with %q, want %q", tc.cgroup, tc.declared, got, tc.want)
			}
			if got := ownerKey(tc.cgroup+"\n", ownerGlobal, root, envOf(nil), true); got != "" {
				t.Errorf("%q took the owner's key %q", tc.cgroup, got)
			}
		})
	}
}

// Every kind of place a seat's shell stands in keeps the seat's key by name: a pane's scope, a multiplexer's, a call's scope in
// the seat's slice, a login's.
func TestASeatsOwnPlacesKeepItsKeyByName(t *testing.T) {
	const manager = "0::/user.slice/user-1000.slice/user@1000.service"
	global := placeRig(t, "muse")
	for name, cgroup := range map[string]string{
		"orca_pane":         paneCgroup,
		"tmux_pane":         manager + "/tmux-spawn-0b1c.scope\n",
		"herdr_pane":        manager + "/app.slice/herdr-server.scope\n",
		"harness_scope":     manager + "/agents.slice/agents-muse.slice/run-p1-i2.scope\n",
		"helper_call":       manager + "/agents.slice/agents-muse.slice/fleet-call-1-1.scope\n",
		"background_task":   manager + "/agents.slice/agents-tools.slice/run-p3-i4.scope\n",
		"scopes_sub_cgroup": manager + "/agents.slice/agents-muse.slice/run-p1-i2.scope/payload\n",
		"login":             loginSession,
	} {
		if key, seat, why := placeKey(cgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": "muse"})); key != keyOf(global, "muse") || seat != "muse" || why != "" {
			t.Errorf("%s: key=%q name=%q why=%q", name, key, seat, why)
		}
	}
}

// A seat's own shell the guard moved keeps its seat: its key recorded the place, so its name, or neither, still finds the key,
// and another seat's name does not.
func TestASeatsMovedShellKeepsItsOwnKey(t *testing.T) {
	global := placeRig(t, "muse", "grok")
	bindPlace(movedUnit, global, envOf(map[string]string{"FLEET_CHAT_NAME": "muse", "FLEETD_KEY_FILE": keyOf(global, "muse")}))
	for _, env := range []map[string]string{nil, {"FLEET_CHAT_NAME": "muse"}} {
		if key, name, why := placeKey(movedUnit, global, envOf(env)); key != keyOf(global, "muse") || name != "muse" || why != "" {
			t.Errorf("env %v: key=%q name=%q why=%q", env, key, name, why)
		}
	}
	if key, _, why := placeKey(movedUnit, global, envOf(map[string]string{"FLEET_CHAT_NAME": "grok"})); key != "" || why == "" {
		t.Errorf("another seat's name took %q, why=%q", key, why)
	}
}

// A moved unit with a terminal (systemd-run --pty) and no name is refused the owner's key, as it was before the move.
func TestAMovedUnitNeverTakesTheOwnersKey(t *testing.T) {
	global, root := ownerRig(t)
	if got := ownerKey(startedUnit, global, root, envOf(nil), true); got != "" {
		t.Errorf("cgroup %q took %q", strings.TrimSpace(startedUnit), got)
	}
	for _, tc := range movedCases() {
		t.Run(tc.name, func(t *testing.T) {
			if got := ownerKey(tc.cgroup, global, root, envOf(nil), true); got != "" {
				t.Errorf("cgroup %q took %q", strings.TrimSpace(tc.cgroup), got)
			}
		})
	}
}

// ownkey.MovedScope is the guard's own prefix, read from the settings catalog a release carries beside this client.
func TestMovedScopeIsTheGuardsPrefix(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join(testdir.Dir(t), "fleetd", "defaults.json"))
	if err != nil {
		t.Fatal(err)
	}
	var doc struct {
		Keys map[string]struct {
			Default any `json:"default"`
		} `json:"keys"`
	}
	if err := json.Unmarshal(raw, &doc); err != nil {
		t.Fatal(err)
	}
	if got := doc.Keys["tierguard.unit_prefix"].Default; got != ownkey.MovedScope {
		t.Fatalf("tierguard.unit_prefix is %v, ownkey.MovedScope %q", got, ownkey.MovedScope)
	}
}
