// Package ownkey says which key a process of an agent proves itself with, for every program of the client that reads
// FLEETD_KEY_FILE: fleet, fab, fleetc and fabc.
//
// Which file that is, only the start decides (fleetd-seats duty/start.rs key_place, the setting seats.key_dir). It says so a
// second time in Chosen, which no profile sets.
package ownkey

import (
	"encoding/json"
	"errors"
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"strconv"
	"strings"
	"syscall"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/seatkey"
	"github.com/akapug/fleet/client/internal/sock"
)

// Cgroup is where the kernel says which cgroup, and so which unit, this process runs in.
const Cgroup = "/proc/self/cgroup"

// FrontDir is the front's state root under the fleet global dir (the grandparent of the socket routes.json names; a test
// holds the two equal).
const FrontDir = "fleetd-front"

// HarnessMarks are the environment names an agent harness, or fleet starting one, sets on every shell of the agent. A person's
// terminal and a unit's own program carry none of them.
var HarnessMarks = []string{"CLAUDECODE", "CLAUDE_CODE_SESSION_ID", "CODEX_THREAD_ID", "FLEET_SEAT_HARNESS", "FLEET_AGENT_HARNESS"}

// Chosen names the agent's own key file as its start chose it, whether a key stood there then or not; it is empty when
// seats.key_dir is. An agent started by a fleetd from before this name carries none.
const Chosen = "FLEET_SEAT_KEY_FILE"

// said holds the process that has printed Take's line. An exec keeps the process, so `fab` and the fabc it becomes say it once.
const said = "FLEET_KEY_SAID"

// Take sets FLEETD_KEY_FILE to the agent's own key file when this process names an agent and the administrator's key. Every
// program calls it before anything reads FLEETD_KEY_FILE. A --key-file in args wins over the environment wherever a verb reads
// its key, so it goes unmentioned here. cgroup is the file to read this process's cgroup from.
func Take(cgroup string, args []string) {
	if os.Getenv("FLEET_CHAT_NAME") == "" || os.Getenv("FLEETD_KEY_FILE") == "" {
		return
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		return
	}
	raw, _ := os.ReadFile(cgroup) // a Mac has none, and no units either
	own, why := instead(string(raw), global, os.LookupEnv)
	if own != "" {
		os.Setenv("FLEETD_KEY_FILE", own)
		os.Setenv("FLEET_KEY_SOURCE", "place") // as for a seat's key found by its name (cmd/fleet/seatplace.go)
		return
	}
	pid := strconv.Itoa(os.Getpid())
	if why == "" || namesKey(args) || os.Getenv(said) == pid {
		return
	}
	os.Setenv(said, pid)
	fmt.Fprintln(os.Stderr, "fleet: "+why)
}

// instead is the key file an agent's process proves with in place of the administrator's, or "". why is the line to say when
// the agent has no key file that can be taken, and the administrator's stands. cgroup is /proc/self/cgroup's text.
func instead(cgroup, global string, lookup func(string) (string, bool)) (own, why string) {
	getenv := func(name string) string { value, _ := lookup(name); return value }
	rawName, key := getenv("FLEET_CHAT_NAME"), getenv("FLEETD_KEY_FILE")
	name := CurrentName(global, rawName)
	if key == "" || !SeatName.MatchString(name) || !isAdmins(key, global, getenv("FLEETD_SOCK")) {
		return "", ""
	}
	// A unit may be given the administrator's key and a name to post under: its file says so, and no profile is read. An agent
	// that fleetd, itself a unit, started runs in that unit too, and has its harness's mark.
	if (UnitOf(cgroup) != "" || MovedScopeOf(cgroup) != "") && !marked(getenv) {
		return "", ""
	}
	own, given := lookup(Chosen)
	if !given {
		own = filepath.Join(global, KeyDir, name+".json")
	} else if name != rawName && filepath.Base(own) == rawName+".json" {
		own = filepath.Join(filepath.Dir(own), name+".json")
	}
	fault := notOwn(own, name)
	if fault == "" && Same(own, key) {
		fault = own + " is the administrator's key too"
	}
	if fault == "" {
		return own, ""
	}
	return "", fmt.Sprintf("%s runs this with the administrator's key: FLEETD_KEY_FILE names that one, and %s. "+
		"If a line in the shell profile sets it, change that line to: "+
		"export FLEETD_KEY_FILE=\"${FLEETD_KEY_FILE:-$HOME/.fleet/_global/fleetd-front/admin-key.json}\"", name, fault)
}

// notOwn says why path is not taken as name's own key file, or "". A key file is its seat's by its file name; a name written
// inside one must be the seat's too. Nothing of what the file holds is in the answer.
func notOwn(path, name string) string {
	if path == "" {
		return "fleet started it with no key file (the setting seats.key_dir is empty)"
	}
	if filepath.Base(path) != name+".json" {
		return path + " is not " + name + "'s key file by its name"
	}
	info, err := os.Lstat(path)
	if errors.Is(err, fs.ErrNotExist) {
		return name + " has no key file at " + path
	}
	if err != nil {
		return path + " cannot be read"
	}
	if !info.Mode().IsRegular() {
		return path + " is a link or no plain file"
	}
	if st, ok := info.Sys().(*syscall.Stat_t); !ok || int(st.Uid) != os.Geteuid() {
		return path + " belongs to another user"
	}
	var doc struct {
		Name *string `json:"name"`
	}
	if raw, err := os.ReadFile(path); err != nil || json.Unmarshal(raw, &doc) != nil {
		return path + " cannot be read as a key file"
	}
	if doc.Name != nil && *doc.Name != name {
		return path + " says it is another agent's key"
	}
	return ""
}

// isAdmins: key is the administrator's key file of this home's front, or of the front FLEETD_SOCK names.
func isAdmins(key, global, socket string) bool {
	if Same(key, filepath.Join(global, FrontDir, seatkey.AdminFile)) {
		return true
	}
	return socket != "" && Same(key, filepath.Join(sock.StateRoot(socket), seatkey.AdminFile))
}

func marked(getenv func(string) string) bool {
	for _, mark := range HarnessMarks {
		if getenv(mark) != "" {
			return true
		}
	}
	return false
}

// namesKey: the words before any `--` name a key file.
func namesKey(args []string) bool {
	for _, arg := range args {
		if arg == "--" {
			return false
		}
		if flag, _, _ := strings.Cut(arg, "="); flag == "--key-file" || flag == "-key-file" {
			return true
		}
	}
	return false
}

var SeatName = regexp.MustCompile(`\A[A-Za-z0-9._-]{1,64}\z`)

// KeyDir is where each seat's enrolled key file lives under the fleet global dir (fleetd setting seats.key_dir's default).
const KeyDir = "keys"

// Of is the seat's own key file in the global dir's key directory, when it is a regular file; "" otherwise.
func Of(global, seat string) string {
	if !SeatName.MatchString(seat) {
		return ""
	}
	path := filepath.Join(global, KeyDir, seat+".json")
	if info, err := os.Stat(path); err == nil && info.Mode().IsRegular() {
		return path
	}
	return ""
}

// Same: a and b name one file (a key named through the front's projected key directory is the same key).
func Same(a, b string) bool {
	if filepath.Clean(a) == filepath.Clean(b) {
		return true
	}
	x, errX := os.Stat(a)
	y, errY := os.Stat(b)
	return errX == nil && errY == nil && os.SameFile(x, y)
}

// userManager is a user's own systemd manager, a .service every pane, shell and user unit of that login lives below.
var userManager = regexp.MustCompile(`\Auser@[0-9]+\.service\z`)

// UnitOf is the systemd service whose cgroup holds this process, from /proc/self/cgroup's text: the outermost .service of the
// path, below the user manager when the path goes through one. A unit may make cgroups of its own below itself (Delegate=), under
// any name, so an element further in is the unit's word, not systemd's. "" when only the user manager is above the process: a
// shell's or a seat's scope must never read as it. A process in a scope beside the unit is no longer in the unit's cgroup and
// reads as none.
func UnitOf(cgroup string) string {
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

// MovedScope is the prefix of the scope the front's guard moves a unit asked for with no slice into, a fraction of a second after
// it starts (matching tierguard::UNIT_PREFIX; a test holds the two equal). The move takes the .service out of the process's cgroup, so
// nothing there says any more whether a unit or a shell started it.
const MovedScope = "fleet-escape-"

// MovedScopeOf is the innermost scope or slice the front's guard moved a process into under the user manager, from
// /proc/self/cgroup's text, without seatPlace's placeName filter (a moved unit's name may carry systemd escapes, exceed
// 200 bytes, sit above a per-call scope or above a delegated sub-cgroup); "" otherwise.
func MovedScopeOf(cgroup string) string {
	escapedPrefix := strings.ReplaceAll(MovedScope, "-", `\x2d`)
	for _, line := range strings.Split(strings.TrimSpace(cgroup), "\n") {
		parts := strings.SplitN(line, ":", 3)
		if len(parts) != 3 || parts[0] != "0" {
			continue
		}
		elems := strings.Split(strings.Trim(parts[2], "/"), "/")
		at := -1
		for i, elem := range elems {
			if strings.HasPrefix(elem, "user@") && strings.HasSuffix(elem, ".service") {
				at = i
			}
		}
		if at < 0 {
			return ""
		}
		for i := len(elems) - 1; i > at; i-- {
			elem := elems[i]
			if strings.HasPrefix(elem, MovedScope) && strings.HasSuffix(elem, ".scope") {
				return elem
			}
			if strings.HasSuffix(elem, ".slice") && (strings.HasPrefix(elem, escapedPrefix) || strings.Contains(elem, "-"+escapedPrefix)) {
				return elem
			}
		}
		return ""
	}
	return ""
}
