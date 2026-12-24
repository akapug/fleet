package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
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
	if err := os.MkdirAll(filepath.Join(global, launchKeyDir), 0o700); err != nil {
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

// movedScope is the guard's own prefix, read from the settings catalog a release carries beside this client.
func TestMovedScopeIsTheGuardsPrefix(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "fleetd", "defaults.json"))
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
	if got := doc.Keys["tierguard.unit_prefix"].Default; got != movedScope {
		t.Fatalf("tierguard.unit_prefix is %v, movedScope %q", got, movedScope)
	}
}
