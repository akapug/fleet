package main

import (
	"encoding/json"
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/ownkey"
)

const gcCgroup = "0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-tools.slice/fleet-gc.service\n"

func unitRig(t *testing.T) (record, key string) {
	t.Helper()
	dir := t.TempDir()
	key = filepath.Join(dir, "fleet-gc.service.json")
	if err := os.WriteFile(key, []byte(`{"public_key_hex": "00"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	record = filepath.Join(dir, unitIdentities)
	raw, _ := json.Marshal(map[string]any{"units": map[string]any{
		"fleet-gc.service":        map[string]string{"name": "fleet-gc.service", "key": key},
		"fleet-stale-bot.service": map[string]string{"name": "stale-bot", "key": key},
	}})
	if err := os.WriteFile(record, raw, 0o600); err != nil {
		t.Fatal(err)
	}
	return record, key
}

func envOf(m map[string]string) func(string) string { return func(k string) string { return m[k] } }

// The unit is the outermost .service below the user manager: a cgroup the unit made below itself is still the unit's, whatever
// its name, and nothing reads as user@N.service because it lives under it.
func TestUnitOfReadsTheOutermostServiceBelowTheUserManager(t *testing.T) {
	for cgroup, want := range map[string]string{
		gcCgroup: "fleet-gc.service",
		"0::/user.slice/user-1000.slice/user@1000.service/app.slice/box.service/payload\n":            "box.service",
		"0::/user.slice/user-1000.slice/user@1000.service/app.slice/box.service/a/b.scope\n":          "box.service",
		"0::/user.slice/user-1000.slice/user@1000.service/app.slice/box.service/fleet-gc.service\n":   "box.service",
		"0::/user.slice/user-1000.slice/user@1000.service/app.slice/user@7.service/payload\n":         "user@7.service",
		"0::/user.slice/user-1000.slice/user@1000.service/app.slice/box@1.service/user@7.service/x\n": "box@1.service",
		"0::/system.slice/box.service/payload\n":                                                      "box.service",
		"0::/user.slice/user-1000.slice/user@1000.service/init.scope\n":                               "",
		"0::/user.slice/user-1000.slice/user@1000.service/app.slice/box.service.d/run-p1.scope\n":     "",
		"0::/user.slice/user-1000.slice/user@1000.service/agents.slice/agents-x.slice/run-p1.scope\n": "",
		"0::/user.slice/user-1000.slice/session-2.scope\n":                                            "",
		"12:pids:/x.service\n": "",
		"":                     "",
	} {
		if got := ownkey.UnitOf(cgroup); got != want {
			t.Errorf("UnitOf(%q) = %q, want %q", cgroup, got, want)
		}
	}
}

func TestAnEnrolledUnitGetsItsOwnKey(t *testing.T) {
	record, key := unitRig(t)
	if got, _, _ := unitKey(gcCgroup, record, envOf(map[string]string{"INVOCATION_ID": "abc"})); got != key {
		t.Fatalf("enrolled unit got %q, want %q", got, key)
	}
	named := "0::/user.slice/user@1000.service/app.slice/fleet-stale-bot.service\n"
	if got, _, _ := unitKey(named, record, envOf(map[string]string{"INVOCATION_ID": "abc", "FLEET_CHAT_NAME": "Stale-Bot"})); got != key {
		t.Fatalf("a unit naming its own enrolled name got %q", got)
	}
	// A unit's child that its script ran with a pared environment is still in the unit's cgroup, and still the unit.
	if got, _, _ := unitKey(gcCgroup, record, envOf(map[string]string{})); got != key {
		t.Fatalf("a unit's child with no INVOCATION_ID got %q, want %q", got, key)
	}
}

// A unit's script that labels its post with a seat name the unit wasn't enrolled under gets no key, and says why:
// the silence read as "no seat key".
func TestADeclaredNameTheUnitWasNotEnrolledUnderSaysSo(t *testing.T) {
	record, _ := unitRig(t)
	got, _, why := unitKey(gcCgroup, record, envOf(map[string]string{"FLEET_CHAT_NAME": "box-booking"}))
	if got != "" {
		t.Fatalf("got key %q, want none", got)
	}
	for _, want := range []string{"fleet-gc.service is enrolled as fleet-gc.service", "FLEET_CHAT_NAME=box-booking",
		"fleet unit enrol fleet-gc.service --name box-booking --apply"} {
		if !strings.Contains(why, want) {
			t.Errorf("why %q lacks %q", why, want)
		}
	}
	if _, _, why := unitKey(gcCgroup, record, envOf(map[string]string{})); why != "" {
		t.Errorf("an enrolled unit's own process said %q", why)
	}
}

// Each case is a caller this must leave exactly as it was: no widening.
func TestNoKeyForAnyoneElse(t *testing.T) {
	record, _ := unitRig(t)
	cases := map[string]struct {
		cgroup string
		env    map[string]string
	}{
		"already names a key":          {gcCgroup, map[string]string{"INVOCATION_ID": "a", "FLEETD_KEY_FILE": "/k.json"}},
		"a unit nobody enrolled":       {"0::/user.slice/user@1000.service/app.slice/other.service\n", map[string]string{"INVOCATION_ID": "a"}},
		"a seat inside the unit":       {gcCgroup, map[string]string{"INVOCATION_ID": "a", "FLEET_CHAT_NAME": "lead-seat"}},
		"a scope, not a service":       {"0::/user.slice/user@1000.service/agents.slice/run-r9.scope\n", map[string]string{"INVOCATION_ID": "a"}},
		"the record is somewhere else": {gcCgroup, map[string]string{"INVOCATION_ID": "a"}},
	}
	for name, c := range cases {
		path := record
		if name == "the record is somewhere else" {
			path = filepath.Join(t.TempDir(), unitIdentities)
		}
		if got, _, _ := unitKey(c.cgroup, path, envOf(c.env)); got != "" {
			t.Errorf("%s: got key %q, want none", name, got)
		}
	}
}

func TestARecordNamingNoFileOrARelativePathGivesNoKey(t *testing.T) {
	dir := t.TempDir()
	record := filepath.Join(dir, unitIdentities)
	for _, key := range []string{filepath.Join(dir, "absent.json"), "keys/fleet-gc.service.json", dir} {
		raw, _ := json.Marshal(map[string]any{"units": map[string]any{"fleet-gc.service": map[string]string{"name": "fleet-gc.service", "key": key}}})
		os.WriteFile(record, raw, 0o600)
		if got, _, _ := unitKey(gcCgroup, record, envOf(map[string]string{"INVOCATION_ID": "a"})); got != "" {
			t.Errorf("key %q gave %q", key, got)
		}
	}
	os.WriteFile(record, []byte("{not json"), 0o600)
	if got, _, _ := unitKey(gcCgroup, record, envOf(map[string]string{"INVOCATION_ID": "a"})); got != "" {
		t.Errorf("an unreadable record gave %q", got)
	}
}

func TestUnitIdentityMarksTheKeySourceUnit(t *testing.T) {
	home := t.TempDir()
	global := filepath.Join(home, "_global")
	key := filepath.Join(global, "keys", "fleet-gc.service.json")
	if err := os.MkdirAll(filepath.Dir(key), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(key, []byte(`{"public_key_hex": "00"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	record := filepath.Join(global, unitIdentities)
	raw, _ := json.Marshal(map[string]any{"units": map[string]any{
		"fleet-gc.service": map[string]string{"name": "fleet-gc.service", "key": key}}})
	if err := os.WriteFile(record, raw, 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FLEETD_KEY_FILE", "")
	os.Unsetenv("FLEETD_KEY_FILE")
	os.Unsetenv("FLEET_KEY_SOURCE")
	cgroup := filepath.Join(home, "cgroup")
	if err := os.WriteFile(cgroup, []byte(gcCgroup), 0o600); err != nil {
		t.Fatal(err)
	}
	old := selfCgroup
	selfCgroup = cgroup
	defer func() { selfCgroup = old }()
	unitIdentity()
	if got := os.Getenv("FLEETD_KEY_FILE"); got != key {
		t.Fatalf("FLEETD_KEY_FILE=%q, want the unit's key", got)
	}
	if got := os.Getenv("FLEET_KEY_SOURCE"); got != "unit" {
		t.Fatalf("FLEET_KEY_SOURCE=%q, want unit", got)
	}
}

// The front sets the key before it execs a fab client it bound (computeroute.go routeEnv), so the client's child
// `fleet chat post` proves the unit too.
func TestOldEnvCarriesTheUnitKey(t *testing.T) {
	record, key := unitRig(t)
	t.Setenv("INVOCATION_ID", "abc")
	t.Setenv("FLEET_CHAT_NAME", "")
	t.Setenv("FLEETD_KEY_FILE", "")
	os.Unsetenv("FLEETD_KEY_FILE")
	if got, _, _ := unitKey(gcCgroup, record, os.Getenv); got != key {
		t.Fatalf("got %q", got)
	}
	os.Setenv("FLEETD_KEY_FILE", key)
	found := false
	for _, kv := range routeEnv(map[string]string{"FABD_CLIENT_ROOT": "/root"}) {
		found = found || kv == "FLEETD_KEY_FILE="+key
	}
	if !found {
		t.Fatal("routeEnv dropped FLEETD_KEY_FILE")
	}
}

// The shape of an enrolled unit's script (box-booking.py, lead-scout.py): the unit's process runs the front, and the front's
// own child, run with an environment that keeps no INVOCATION_ID, only HOME, FLEET_HOME and PATH, is what posts. Both are in
// the unit's cgroup, so the child proves the unit's key. The helper is this test binary run again as that process: it reads its
// cgroup text from the file FLEET_TEST_UNIT_CGROUP names (a unit's cgroup can't be entered from a test) and runs unitIdentity.
func TestAUnitScriptsChildPostSignsAsTheUnit(t *testing.T) {
	if cgroup := os.Getenv("FLEET_TEST_UNIT_CGROUP"); cgroup != "" {
		selfCgroup = cgroup
		unitIdentity()
		child := exec.Command("/bin/sh", "-c", `printf 'key=%s profile=%s\n' "$FLEETD_KEY_FILE" "$FLEET_CELL_PROFILE"`)
		child.Stdout, child.Stderr = os.Stdout, os.Stderr
		if err := child.Run(); err != nil {
			os.Exit(3)
		}
		os.Exit(0)
	}
	home := t.TempDir()
	global := filepath.Join(home, "_global")
	if err := os.MkdirAll(global, 0o700); err != nil {
		t.Fatal(err)
	}
	key := filepath.Join(global, "keys", "box-booking.json")
	os.MkdirAll(filepath.Dir(key), 0o700)
	if err := os.WriteFile(key, []byte(`{"public_key_hex": "00"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	raw, _ := json.Marshal(map[string]any{"units": map[string]any{"box-booking.service": map[string]string{"name": "box-booking", "key": key}}})
	if err := os.WriteFile(filepath.Join(global, unitIdentities), raw, 0o600); err != nil {
		t.Fatal(err)
	}
	cgroup := filepath.Join(home, "cgroup")
	os.WriteFile(cgroup, []byte("0::/user.slice/user-1000.slice/user@1000.service/app.slice/box-booking.service\n"), 0o600)
	run := func(name string, extra ...string) (string, string) {
		helper := exec.Command(os.Args[0], "-test.run=^TestAUnitScriptsChildPostSignsAsTheUnit$")
		helper.Env = append([]string{"PATH=/usr/bin:/bin", "HOME=" + home, "FLEET_HOME=" + home, "FLEET_TEST_UNIT_CGROUP=" + cgroup}, extra...)
		if name != "" {
			helper.Env = append(helper.Env, "FLEET_CHAT_NAME="+name)
		}
		var errb strings.Builder
		helper.Stderr = &errb
		out, err := helper.Output()
		if err != nil {
			t.Fatalf("helper: %v: %s", err, errb.String())
		}
		return strings.TrimSpace(string(out)), errb.String()
	}
	// The old writer seals in its own process with the profile the environment names, so the child names the unit's
	// own profile too, and one the environment names stands.
	for _, name := range []string{"", "box-booking", "Box-Booking"} {
		if out, _ := run(name); out != "key="+key+" profile=box-booking" {
			t.Errorf("FLEET_CHAT_NAME=%q: the unit's child read %q, want key=%s profile=box-booking", name, out, key)
		}
	}
	for _, named := range []string{"FLEET_CELL_PROFILE=other-seat", "DREGG_PROFILE=other-seat", "MELD_AGENT_PROFILE=other-seat"} {
		want := "key=" + key + " profile="
		if strings.HasPrefix(named, "FLEET_CELL_PROFILE=") {
			want += "other-seat"
		}
		if out, _ := run("", named); out != want {
			t.Errorf("%s: the unit's child read %q, want %q", named, out, want)
		}
	}
	if out, stderr := run("lead-scout"); out != "key= profile=" || !strings.Contains(stderr, "box-booking.service is enrolled as box-booking") {
		t.Errorf("another declared name: child read %q, stderr %q", out, stderr)
	}
}

// A verb fleetd serves never reaches an older release, a call with no seat key included: it says what it needs and exits 2.
func TestAMovedVerbWithNoKeyIsRefusedNotHandedOld(t *testing.T) {
	t.Setenv("FLEETD_KEY_FILE", "")
	os.Unsetenv("FLEETD_KEY_FILE")
	for _, verb := range [][2]string{{"handoff", "check"}, {"seat", "where"}} {
		if got := serveCLI(verb[0], verb[1])([]string{"x"}, routeCall{}); !got.served || got.exit != 2 {
			t.Fatalf("%v, no key: %+v", verb, got)
		}
	}
}

// fleet settings is served here for every key, a write carrying --owner-said included (taken, not read), so the spelling
// routes new and no not_yet row names it. revert --all is served here, and refused: the owner cut it.
func TestSettingsServesTheOwnerDoorSpellings(t *testing.T) {
	table, err := readRoutes(testdir.Dir(t))
	if err != nil {
		t.Fatalf("routes.json did not load: %v", err)
	}
	for _, c := range []struct {
		sub  string
		args []string
	}{
		{"set", []string{"k", "v", "--owner-said", "decide:ab12", "--because", "b"}},
		{"set", []string{"k", "v", "--owner-said=decide:ab12", "--because", "b"}},
		{"revert", []string{"k", "--owner-said", "decide:ab12", "--because", "b"}},
	} {
		if verb, route := table.route("fleet", append([]string{"settings", c.sub}, c.args...)); route != routeNew {
			t.Errorf("settings %s %v: verb %q route %q, want new", c.sub, c.args, verb, route)
		}
	}
	for spelling := range table.NotYet {
		if strings.Contains(spelling, "--owner-said") {
			t.Errorf("not_yet still names %q; fleetd takes it", spelling)
		}
	}
}

// Exercise serve itself: a moved hook spelling must be refused even when the native service cannot be asked. The helper enters
// serve directly, never main/runRouted, so it reads no live process or estate.
func TestMovedHandoffCheckIsRefusedWithoutNativeAnswer(t *testing.T) {
	if mode := os.Getenv("FLEET_TEST_HANDOFF_FALLBACK"); mode != "" {
		raw, err := os.ReadFile(filepath.Join(testdir.Dir(t), "routes.json"))
		if err != nil {
			t.Fatal(err)
		}
		var rt routeTable
		if err := json.Unmarshal(raw, &rt); err != nil {
			t.Fatal(err)
		}
		args := []string{"handoff", "check", "--hook-json"}
		if strings.HasPrefix(mode, "plain-") {
			args = []string{"handoff", "check"}
		}
		verb, route := rt.route("fleet", args)
		_, domain := rt.domainOf("fleet", args)
		if verb != "fleet handoff check" || route != routeNew || domain.Writer != writerNew {
			t.Fatalf("fixture does not exercise the moved handler: %q %q %+v", verb, route, domain)
		}
		if strings.HasSuffix(mode, "miss") {
			routeHandlers[verb] = func(_ []string, _ routeCall) routeOutcome {
				return routeOutcome{miss: os.ErrNotExist}
			}
		}
		serve("", &rt, "fleet", verb, domain, args)
		t.Fatalf("a moved check reached its fallback %q", rt.fallback("fleet", verb, args))
		return
	}
	for _, mode := range []string{"hook-keyless", "hook-miss", "plain-keyless", "plain-miss", "hook-strict-miss"} {
		t.Run(mode, func(t *testing.T) {
			home := t.TempDir()
			helper := exec.Command(os.Args[0], "-test.run=^TestMovedHandoffCheckIsRefusedWithoutNativeAnswer$")
			helper.Env = []string{"HOME=" + home, "FLEET_HOME=" + home, "FLEET_TEST_HANDOFF_FALLBACK=" + mode}
			out, err := helper.CombinedOutput()
			exit, ok := err.(*exec.ExitError)
			if !ok || exit.ExitCode() != 2 || strings.Contains(string(out), "PASS") {
				t.Fatalf("moved check was not refused: %v\n%s", err, out)
			}
		})
	}
}

// danger: refusal: a unit enrolled under the current name would refuse a process whose env still declares its pre-rename FLEET_CHAT_NAME
func TestUnitKeyAcceptsRenamedSeatEnv(t *testing.T) {
	record, key := unitRig(t)
	global := filepath.Dir(record)
	if err := os.MkdirAll(filepath.Join(global, ".state"), 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(global, ".state", "actors.json"),
		[]byte(`{"by_name":{"old-bot":"a1"},"actors":{"a1":{"canonical_name":"stale-bot"}}}`), 0o644); err != nil {
		t.Fatal(err)
	}
	named := "0::/user.slice/user-1000.slice/user@1000.service/app.slice/fleet-stale-bot.service\n"
	got, name, why := unitKey(named, record, envOf(map[string]string{"FLEET_CHAT_NAME": "old-bot"}))
	if got != key || name != "stale-bot" || why != "" {
		t.Fatalf("unitKey refused renamed env: key=%q name=%q why=%q", got, name, why)
	}
}
