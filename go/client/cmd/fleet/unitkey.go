package main

// The old release's own writer signs too. An old verb that appends its rows in its own process (the stale sweep's
// notices) never asks the front: it seals a row with the key of the signing profile the environment names
// (fleet/cell.py signer_profile, FLEET_CELL_PROFILE first) and only a row whose `from` is that profile. A unit
// names none, so the old writer's rows went out UNSIGNED under a name that holds a key, and the signing watchdog
// read them keyed_unsigned. So a unit's process that names no profile takes its enrolled name as
// FLEET_CELL_PROFILE, beside the key.
//
// The cgroup is the whole proof, never an environment variable: systemd puts every process a unit starts, and each of its
// descendants, in the unit's cgroup, and a child can't drop that the way a script's `env=` or `env -i` drops INVOCATION_ID.
//
// Nothing here mints, guesses or widens. A unit the file doesn't name, a caller that already names a key, and a
// process whose FLEET_CHAT_NAME is someone other than the enrolled name (a seat started inside a unit, or a script
// that labels its post with a seat name the unit was not enrolled under) all get nothing, and stay as they were.
// The last case says so on stderr, since the front would refuse its `--seat` anyway.

import (
	"encoding/json"
	"fmt"
	"os"
	"path/filepath"
	"regexp"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
)

const unitIdentities = "unit-identities.json"

// selfCgroup is where the kernel says which cgroup, and so which unit, this process runs in. A var only so a test's helper
// process can read a unit's cgroup text from a file; nothing outside the test binary sets it.
var selfCgroup = "/proc/self/cgroup"

type unitRecord struct {
	Name string `json:"name"`
	Key  string `json:"key"`
}

// userManager is a user's own systemd manager, a .service every pane, shell and user unit of that login lives below.
var userManager = regexp.MustCompile(`\Auser@[0-9]+\.service\z`)

// unitOf is the systemd service whose cgroup holds this process, from /proc/self/cgroup's text: the outermost .service of the
// path, below the user manager when the path goes through one. A unit may make cgroups of its own below itself (Delegate=), under
// any name, so an element further in is the unit's word, not systemd's. "" when only the user manager is above the process: a
// shell's or a seat's scope must never read as it. A process in a scope beside the unit is no longer in the unit's cgroup and
// reads as none.
func unitOf(cgroup string) string {
	for _, line := range strings.Split(strings.TrimSpace(cgroup), "\n") {
		parts := strings.SplitN(line, ":", 3)
		if len(parts) != 3 || parts[0] != "0" {
			continue
		}
		elems := strings.Split(strings.Trim(parts[2], "/"), "/")
		belowManager := false
		for i, elem := range elems {
			if !strings.HasSuffix(elem, ".service") || elem == ".service" {
				continue
			}
			if !belowManager && i < len(elems)-1 && userManager.MatchString(elem) {
				belowManager = true
				continue
			}
			return elem
		}
	}
	return ""
}

// unitKey is the key file this process proves as a unit, or "". getenv reads the caller's environment. why is said on stderr: it is
// set only for an enrolled unit's process that declares another name, the one silence that would read as a missing key.
func unitKey(cgroup, record string, getenv func(string) string) (key, name, why string) {
	if getenv("FLEETD_KEY_FILE") != "" {
		return "", "", ""
	}
	unit := unitOf(cgroup)
	if unit == "" {
		return "", "", ""
	}
	raw, err := os.ReadFile(record)
	if err != nil {
		return "", "", ""
	}
	var doc struct {
		Units map[string]unitRecord `json:"units"`
	}
	if json.Unmarshal(raw, &doc) != nil {
		return "", "", ""
	}
	row, ok := doc.Units[unit]
	if !ok || row.Name == "" || !filepath.IsAbs(row.Key) {
		return "", "", ""
	}
	if name := getenv("FLEET_CHAT_NAME"); name != "" && !strings.EqualFold(name, row.Name) {
		return "", "", fmt.Sprintf("%s is enrolled as %s, but this process declares FLEET_CHAT_NAME=%s, so it proves no key here and "+
			"the front refuses a post as that seat. If the unit posts as %s, enrol it under that name: "+
			"fleet unit enrol %s --name %s --apply", unit, row.Name, name, name, unit, name)
	}
	if info, err := os.Stat(row.Key); err != nil || !info.Mode().IsRegular() {
		return "", "", ""
	}
	return row.Key, row.Name, ""
}

// unitIdentity gives a unit's process its enrolled key before anything here reads FLEETD_KEY_FILE.
func unitIdentity() {
	if os.Getenv("FLEETD_KEY_FILE") != "" {
		return
	}
	raw, err := os.ReadFile(selfCgroup)
	if err != nil {
		return
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		return
	}
	key, name, why := unitKey(string(raw), filepath.Join(global, unitIdentities), os.Getenv)
	if why != "" {
		fmt.Fprintln(os.Stderr, "fleet front: "+why)
	}
	if key != "" {
		os.Setenv("FLEETD_KEY_FILE", key)
		os.Setenv("FLEET_KEY_SOURCE", "unit")
		if !namesProfile(os.Getenv) {
			os.Setenv(envhome.ProfileStamp, name)
		}
	}
}

// namesProfile: the environment already names a signing profile (fleet/cell.py PROFILE_ENV, and the inherited spellings
// fleet/envname.py reads as one), so the unit's name never overrides it.
func namesProfile(getenv func(string) string) bool {
	for _, name := range []string{envhome.ProfileStamp, "DREGG_PROFILE", envhome.InheritedProfileEnv0, envhome.InheritedProfileEnv1} {
		if strings.TrimSpace(getenv(name)) != "" {
			return true
		}
	}
	return false
}
