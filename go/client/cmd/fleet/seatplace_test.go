package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

const (
	paneCgroup    = "0::/user.slice/user-1000.slice/user@1000.service/orca_ptys_d.slice/orca_pty_d_9.scope\n"
	otherPane     = "0::/user.slice/user-1000.slice/user@1000.service/orca_ptys_d.slice/orca_pty_d_31.scope\n"
	movedCall     = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-gemini_2.slice/fleet-call-77-1.scope\n"
	loginSession  = "0::/user.slice/user-1000.slice/session-3.scope\n"
	unitCgroup    = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-tools.slice/fleet-gc.service\n"
	strayCall     = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/fleet-call-77-1.scope\n"
	managerItself = "0::/user.slice/user-1000.slice/user@1000.service\n"
)

// placeRig is a fleet global dir holding the named seats' own key files.
func placeRig(t *testing.T, seats ...string) string {
	t.Helper()
	global := t.TempDir()
	if err := os.MkdirAll(filepath.Join(global, launchKeyDir), 0o700); err != nil {
		t.Fatal(err)
	}
	for _, seat := range seats {
		if err := os.WriteFile(filepath.Join(global, launchKeyDir, seat+".json"), []byte(`{"public_key_hex": "00"}`), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	return global
}

func keyOf(global, seat string) string { return filepath.Join(global, launchKeyDir, seat+".json") }

// A place is the pane's scope, or a moved call's seat slice; a login session, a unit, the manager and a stray call are none.
func TestSeatPlaceIsThePaneScopeOrTheSeatSlice(t *testing.T) {
	cases := map[string]string{
		paneCgroup: "orca_pty_d_9.scope", movedCall: "agents-gemini_2.slice",
		loginSession: "", unitCgroup: "", strayCall: "", managerItself: "", "": "",
		"0::/user.slice/user-1000.slice/user@1000.service/x/run-p1-i2.scope\n": "run-p1-i2.scope",
	}
	for cgroup, want := range cases {
		if got := seatPlace(cgroup); got != want {
			t.Errorf("seatPlace(%q) = %q, want %q", cgroup, got, want)
		}
	}
}

// The muse case: the seat names itself once, its shell is replaced (a compaction), and the fresh shell with neither variable
// finds its own key and name from its pane.
func TestAFreshShellFindsItsSeatsOwnKeyFromItsPlace(t *testing.T) {
	global := placeRig(t, "muse", "grok")
	bindPlace(paneCgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": "muse", "FLEETD_KEY_FILE": keyOf(global, "muse")}))
	key, name, why := placeKey(paneCgroup, global, envOf(nil))
	if key != keyOf(global, "muse") || name != "muse" || why != "" {
		t.Fatalf("fresh shell: key=%q name=%q why=%q", key, name, why)
	}
	// Another pane recorded nothing, so it proves as no one.
	if key, name, why := placeKey(otherPane, global, envOf(nil)); key != "" || name != "" || why != "" {
		t.Fatalf("other pane: key=%q name=%q why=%q", key, name, why)
	}
}

// Two seats recorded on one place: a fresh shell there is refused with both names, and no key is chosen.
func TestAPlaceTwoSeatsRecordedNamesNoneAndSaysSo(t *testing.T) {
	global := placeRig(t, "muse", "grok")
	for _, seat := range []string{"muse", "grok"} {
		bindPlace(paneCgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": seat, "FLEETD_KEY_FILE": keyOf(global, seat)}))
	}
	key, name, why := placeKey(paneCgroup, global, envOf(nil))
	if key != "" || name != "" || !strings.Contains(why, "grok, muse") || !strings.Contains(why, "nothing was guessed") {
		t.Fatalf("shared place: key=%q name=%q why=%q", key, name, why)
	}
}

// A key named anywhere but the seat's own file records nothing: a test's home, another seat's key, or no name.
func TestOnlyASeatsOwnKeyRecordsItsPlace(t *testing.T) {
	global := placeRig(t, "muse", "grok")
	elsewhere := filepath.Join(t.TempDir(), "muse.json")
	if err := os.WriteFile(elsewhere, []byte(`{}`), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, env := range []map[string]string{
		{"FLEET_CHAT_NAME": "muse", "FLEETD_KEY_FILE": elsewhere},
		{"FLEET_CHAT_NAME": "muse", "FLEETD_KEY_FILE": keyOf(global, "grok")},
		{"FLEETD_KEY_FILE": keyOf(global, "muse")},
		{"FLEET_CHAT_NAME": "nokey", "FLEETD_KEY_FILE": keyOf(global, "nokey")},
	} {
		bindPlace(paneCgroup, global, envOf(env))
	}
	bindPlace(loginSession, global, envOf(map[string]string{"FLEET_CHAT_NAME": "muse", "FLEETD_KEY_FILE": keyOf(global, "muse")}))
	if _, err := os.Stat(filepath.Join(global, seatPlaces)); !os.IsNotExist(err) {
		t.Fatalf("a place was recorded: %v", err)
	}
}

// A declared name takes that seat's own key (a seat whose launch names it); a named key is never replaced; a declared
// name with no key file, or a recorded seat whose key is gone, gets nothing.
func TestADeclaredNameTakesOnlyItsOwnKey(t *testing.T) {
	global := placeRig(t, "morph-node")
	if key, name, _ := placeKey(loginSession, global, envOf(map[string]string{"FLEET_CHAT_NAME": "morph-node"})); key != keyOf(global, "morph-node") || name != "morph-node" {
		t.Fatalf("declared name: key=%q name=%q", key, name)
	}
	if key, _, _ := placeKey(paneCgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": "ghost"})); key != "" {
		t.Fatalf("declared name with no key file got %q", key)
	}
	if key, _, _ := placeKey(paneCgroup, global, envOf(map[string]string{"FLEETD_KEY_FILE": "/x.json"})); key != "" {
		t.Fatalf("a named key was replaced with %q", key)
	}
	if err := os.MkdirAll(filepath.Join(global, seatPlaces, "orca_pty_d_9.scope"), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(global, seatPlaces, "orca_pty_d_9.scope", "gone"), nil, 0o600); err != nil {
		t.Fatal(err)
	}
	if key, name, why := placeKey(paneCgroup, global, envOf(nil)); key != "" || name != "" || why != "" {
		t.Fatalf("a seat with no key file was taken: key=%q name=%q why=%q", key, name, why)
	}
}

// task/12912: the daemon's actor record reads the key's source off the environment the front execs with,
// so a key seatIdentity resolved from the place is marked `place` — a shell that named FLEETD_KEY_FILE
// itself carries no mark and reads as `env` beside its declared name.
func TestSeatIdentityMarksAPlaceResolvedKey(t *testing.T) {
	home := t.TempDir()
	global := filepath.Join(home, "_global")
	if err := os.MkdirAll(filepath.Join(global, launchKeyDir), 0o700); err != nil {
		t.Fatal(err)
	}
	for _, seat := range []string{"muse", "grok"} {
		if err := os.WriteFile(filepath.Join(global, launchKeyDir, seat+".json"), []byte(`{"public_key_hex": "00"}`), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("FLEETD_KEY_FILE", "")
	os.Unsetenv("FLEETD_KEY_FILE")
	os.Unsetenv("FLEET_KEY_SOURCE")
	// The pane was recorded for muse once, as a seat that named itself did.
	bindPlace(paneCgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": "muse", "FLEETD_KEY_FILE": keyOf(global, "muse")}))
	cgroup := filepath.Join(home, "cgroup")
	if err := os.WriteFile(cgroup, []byte(paneCgroup), 0o600); err != nil {
		t.Fatal(err)
	}
	old := selfCgroup
	selfCgroup = cgroup
	defer func() { selfCgroup = old }()
	seatIdentity()
	if got := os.Getenv("FLEETD_KEY_FILE"); got != keyOf(global, "muse") {
		t.Fatalf("FLEETD_KEY_FILE=%q, want the place's seat key", got)
	}
	if got := os.Getenv("FLEET_KEY_SOURCE"); got != "place" {
		t.Fatalf("FLEET_KEY_SOURCE=%q, want place", got)
	}
	if got := os.Getenv("FLEET_CHAT_NAME"); got != "muse" {
		t.Fatalf("FLEET_CHAT_NAME=%q, want muse", got)
	}
}

// The enrol door runs for a seat with no key file of its own, and only then: a seat that has one, a planning call, a name that
// is no seat and a release without the door all run nothing.
func TestTheEnrolDoorRunsOnlyForASeatWithNoKey(t *testing.T) {
	global := placeRig(t, "muse")
	release := t.TempDir()
	if got := enrolArgv(release, global, "kimi"); got != nil {
		t.Fatalf("a release without the door ran %q", got)
	}
	if err := os.MkdirAll(filepath.Join(release, "scripts"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(release, enrolDoorFile), []byte("#"), 0o644); err != nil {
		t.Fatal(err)
	}
	want := []string{enrolDoorPython, "-I", filepath.Join(release, enrolDoorFile), "--seat", "kimi", "--enrol-only", "--apply"}
	if got := enrolArgv(release, global, "kimi"); strings.Join(got, " ") != strings.Join(want, " ") {
		t.Fatalf("enrolArgv = %q, want %q", got, want)
	}
	for _, seat := range []string{"muse", "../x", ""} {
		if got := enrolArgv(release, global, seat); got != nil {
			t.Fatalf("enrolArgv(%q) = %q, want none", seat, got)
		}
	}
	for _, args := range [][]string{{"kimi", "--dry-run"}, {"kimi", "--print"}, {"--help"}, nil} {
		if got := addedSeat(args); got != "" {
			t.Fatalf("addedSeat(%q) = %q, want none", args, got)
		}
	}
	if got := addedSeat([]string{"kimi", "--harness", "vendor-cli", "--", "--print"}); got != "kimi" {
		t.Fatalf("addedSeat read past --: %q", got)
	}
}

// 12-02 (meta 0b7c0378): a keyless unit whose environment declares a seat's name took that seat's own key and signed as it.
// A unit proves only as its enrolled identity (unitkey.go) or as no one, and says why; a seat's pane and a login shell are
// unchanged.
func TestAUnitNeverTakesASeatKeyByName(t *testing.T) {
	global := placeRig(t, "fleet-front-expert", "morph-node")
	key, name, why := placeKey(unitCgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": "fleet-front-expert"}))
	if key != "" || name != "" {
		t.Fatalf("a unit declaring a seat name took key=%q name=%q", key, name)
	}
	if !strings.Contains(why, "fleet-gc.service") || !strings.Contains(why, "never proves with a seat's key") {
		t.Fatalf("a refused unit must say why, got %q", why)
	}
	if key, name, why := placeKey(unitCgroup, global, envOf(nil)); key != "" || name != "" || why != "" {
		t.Fatalf("a keyless unit naming no one: key=%q name=%q why=%q", key, name, why)
	}
	// unchanged: a login shell or a seat's pane that declares its own name still takes its own key
	if key, _, _ := placeKey(loginSession, global, envOf(map[string]string{"FLEET_CHAT_NAME": "morph-node"})); key != keyOf(global, "morph-node") {
		t.Fatalf("a login shell declaring its seat lost its key: %q", key)
	}
	if key, _, _ := placeKey(paneCgroup, global, envOf(map[string]string{"FLEET_CHAT_NAME": "fleet-front-expert"})); key != keyOf(global, "fleet-front-expert") {
		t.Fatalf("a seat pane declaring its name lost its key: %q", key)
	}
}
