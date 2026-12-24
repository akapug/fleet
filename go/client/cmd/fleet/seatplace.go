package main

// What survives the new shell is where the kernel placed it: every shell a seat's harness starts sits in that harness's pane
// scope (or, for a call the hub-cost wrapper moved into its own fleet-call scope, in the seat's agents-<seat> slice), and a child
// can't leave it the way it drops a variable. So:
//
//   - A process that names both its key and its name, where the key is that seat's own file in the fleet global dir's key
//     directory, records that its place belongs to that seat: one empty file, <global>/.state/seat-places/<place>/<seat>.
//   - A process that names neither takes the one seat its place records, its key file and its name. A place two seats have
//     recorded names no one: the shell is refused with both names, and nothing is guessed.
//   - A process that names only FLEET_CHAT_NAME takes that seat's own key file when one exists, in the global dir of the fleet
//     home it runs under (the same rule on a node whose own fleetd enrolled its seats).
//
// Nothing here mints, reads a key's contents or widens: fleetd still proves every call with the key. A process under no user
// manager (a login session's session-N.scope holds every shell of that login, never one seat) has no place, nor does a unit,
// which has its own identity (unitkey.go).

import (
	"fmt"
	"io/fs"
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"sort"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
)

// seatPlaces is where a place's seats are recorded, under the fleet global dir.
const seatPlaces = ".state/seat-places"

const perCallScope = "fleet-call-"

// movedScope is the prefix of the scope the front's guard moves a unit asked for with no slice into, a fraction of a second after
// it starts (tierguard.unit_prefix; a test holds the two equal). The move takes the .service out of the process's cgroup, so
// nothing there says any more whether a unit or a shell started it.
const movedScope = "fleet-escape-"

const seatSlicePrefix = "agents-"

// placeName is a cgroup element that can name a place's directory.
var placeName = regexp.MustCompile(`\A[A-Za-z0-9._@:-]{1,200}\z`)

// movedScopeOf is the innermost scope or slice the front's guard moved a process into under the user manager, from
// /proc/self/cgroup's text, without seatPlace's placeName filter (a moved unit's name may carry systemd escapes, exceed
// 200 bytes, sit above a per-call scope or above a delegated sub-cgroup); "" otherwise.
func movedScopeOf(cgroup string) string {
	escapedPrefix := strings.ReplaceAll(movedScope, "-", `\x2d`)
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
			if strings.HasPrefix(elem, movedScope) && strings.HasSuffix(elem, ".scope") {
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

// seatPlace is this process's place, from /proc/self/cgroup's text: the deepest element under the user manager, past a per-call
// scope; "" when there is none.
func seatPlace(cgroup string) string {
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
		rest := elems[at+1:]
		moved := len(rest) > 0 && strings.HasPrefix(rest[len(rest)-1], perCallScope)
		if moved {
			rest = rest[:len(rest)-1]
		}
		if len(rest) == 0 {
			return ""
		}
		leaf := rest[len(rest)-1]
		if !placeName.MatchString(leaf) || leaf == "." || leaf == ".." {
			return ""
		}
		if moved {
			if strings.HasPrefix(leaf, seatSlicePrefix) && strings.HasSuffix(leaf, ".slice") {
				return leaf
			}
			return ""
		}
		if strings.HasSuffix(leaf, ".scope") {
			return leaf
		}
		return ""
	}
	return ""
}

// ownKey is the seat's own key file in the global dir's key directory, when it is a regular file; "" otherwise.
func ownKey(global, seat string) string {
	if !launchSeatName.MatchString(seat) {
		return ""
	}
	path := filepath.Join(global, launchKeyDir, seat+".json")
	if info, err := os.Stat(path); err == nil && info.Mode().IsRegular() {
		return path
	}
	return ""
}

// sameFile: a and b name one file (a key named through the front's projected key directory is the same key).
func sameFile(a, b string) bool {
	if filepath.Clean(a) == filepath.Clean(b) {
		return true
	}
	x, errX := os.Stat(a)
	y, errY := os.Stat(b)
	return errX == nil && errY == nil && os.SameFile(x, y)
}

// bindPlace records this process's place for the seat it names, once: only when it names both its name and that seat's own key
// file. A key named anywhere else (a test's home, another estate) records nothing.
func bindPlace(cgroup, global string, getenv func(string) string) {
	name, key := getenv("FLEET_CHAT_NAME"), getenv("FLEETD_KEY_FILE")
	own := ownKey(global, name)
	if own == "" || key == "" || !sameFile(key, own) {
		return
	}
	place := seatPlace(cgroup)
	if place == "" {
		return
	}
	dir := filepath.Join(global, seatPlaces, place)
	marker := filepath.Join(dir, name)
	if _, err := os.Lstat(marker); err == nil {
		return
	}
	if os.MkdirAll(dir, 0o700) != nil {
		return
	}
	if f, err := os.OpenFile(marker, os.O_WRONLY|os.O_CREATE|os.O_EXCL, 0o600); err == nil {
		f.Close()
	}
}

// placeSeats are the seats recorded for a place that still have their own key file, sorted.
func placeSeats(global, place string) []string {
	entries, err := os.ReadDir(filepath.Join(global, seatPlaces, place))
	if err != nil {
		return nil
	}
	var seats []string
	for _, entry := range entries {
		if entry.Type()&fs.ModeType == 0 && ownKey(global, entry.Name()) != "" {
			seats = append(seats, entry.Name())
		}
	}
	sort.Strings(seats)
	return seats
}

// placeKey is the key file and name a process with no FLEETD_KEY_FILE proves as, or "". why is said on stderr: set only when a
// place two seats recorded refused to choose.
func placeKey(cgroup, global string, getenv func(string) string) (key, name, why string) {
	if getenv("FLEETD_KEY_FILE") != "" {
		return "", "", ""
	}
	// A systemd unit proves as its own enrolled identity (unitkey.go), set before this runs, or as no one. It never
	// takes a seat's key because its environment names that seat.
	if unit := unitOf(cgroup); unit != "" {
		if declared := getenv("FLEET_CHAT_NAME"); declared != "" {
			return "", "", fmt.Sprintf("%s declares FLEET_CHAT_NAME=%s, but a unit never proves with a seat's key: it proves as "+
				"its own identity (fleet unit enrol %s --name %s --apply) or as no one", unit, declared, unit, unit)
		}
		return "", "", ""
	}
	place := seatPlace(cgroup)
	if declared := getenv("FLEET_CHAT_NAME"); declared != "" {
		// In a moved scope a name is proof only where that seat's own key recorded the place.
		if moved := movedScopeOf(cgroup); moved != "" && (place == "" || !slices.Contains(placeSeats(global, place), declared)) {
			return "", "", fmt.Sprintf("%s holds a process fleet moved out of the unit or scope it started in, so its "+
				"FLEET_CHAT_NAME=%s proves no seat: run it from that seat's own shell, or start the unit under a name of its own "+
				"(systemd-run --unit) and enrol that name (fleet unit enrol)", moved, declared)
		}
		if key := ownKey(global, declared); key != "" {
			return key, declared, ""
		}
		return "", "", ""
	}
	if place == "" {
		return "", "", ""
	}
	seats := placeSeats(global, place)
	switch len(seats) {
	case 0:
		return "", "", ""
	case 1:
		return ownKey(global, seats[0]), seats[0], ""
	}
	return "", "", fmt.Sprintf("this shell's place %s is recorded for %d seats (%s), so it names none and nothing was guessed; "+
		"set FLEET_CHAT_NAME to the seat this shell is", place, len(seats), strings.Join(seats, ", "))
}

// seatIdentity gives a seat's fresh shell its own key, or records the place of one that names it, before anything reads
// FLEETD_KEY_FILE. A unit's key (unitkey.go) is set first and wins.
func seatIdentity() {
	raw, err := os.ReadFile(selfCgroup)
	if err != nil {
		return
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		return
	}
	if os.Getenv("FLEETD_KEY_FILE") != "" {
		bindPlace(string(raw), global, os.Getenv)
		return
	}
	key, name, why := placeKey(string(raw), global, os.Getenv)
	if why != "" {
		fmt.Fprintln(os.Stderr, "fleet front: "+why)
	}
	if key == "" {
		return
	}
	os.Setenv("FLEETD_KEY_FILE", key)
	os.Setenv("FLEET_KEY_SOURCE", "place")
	if os.Getenv("FLEET_CHAT_NAME") == "" {
		os.Setenv("FLEET_CHAT_NAME", name)
	}
	if !namesProfile(os.Getenv) {
		os.Setenv(envhome.ProfileStamp, name)
	}
}
