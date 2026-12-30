package ownkey

import (
	"encoding/json"
	"errors"
	"io/fs"
	"os"
	"path/filepath"
	"strings"

	"github.com/akapug/fleet/client/internal/envhome"
)

// CurrentName resolves a seat name written down before a rename (such as a frozen
// FLEET_CHAT_NAME in a running process) to the name its seat carries now via
// <global>/.state/actors.json, matching Rust's fleetd_seats::record::current_name.
// A name stays its own while a live seat record holds it in <global>/fleetd-front/seats
// (or a legacy seat folder under <global>/seats) or when that record cannot be read.
func CurrentName(global, name string) string {
	if global == "" || name == "" {
		return name
	}
	now := lineageTarget(global, name)
	if now == "" || strings.EqualFold(now, name) || !validLineageSeat(now) {
		return name
	}
	if holdsLiveSeatRecord(global, name) {
		return name
	}
	return now
}

func SameSeat(global, a, b string) bool {
	a = strings.TrimPrefix(strings.TrimSpace(a), "@")
	b = strings.TrimPrefix(strings.TrimSpace(b), "@")
	if a == "" || b == "" {
		return false
	}
	if strings.EqualFold(a, b) {
		return true
	}
	return strings.EqualFold(CurrentName(global, a), CurrentName(global, b))
}

// CurrentSeat reads FLEET_CHAT_NAME from getenv and resolves it through CurrentName.
func CurrentSeat(global string, getenv func(string) string) string {
	raw := getenv("FLEET_CHAT_NAME")
	if raw == "" {
		return ""
	}
	return CurrentName(global, raw)
}

// CurrentSeatEnv reads FLEET_CHAT_NAME from the process environment and resolves it
// against the process's fleet global directory.
func CurrentSeatEnv() string {
	raw := os.Getenv("FLEET_CHAT_NAME")
	if raw == "" {
		return ""
	}
	global, err := envhome.GlobalDir()
	if err != nil {
		return raw
	}
	return CurrentName(global, raw)
}

// GlobalFromState returns the fleet global directory for a state root (unwrapping a
// trailing fleetd-front segment when present).
func GlobalFromState(root string) string {
	if root == "" {
		return ""
	}
	clean := filepath.Clean(root)
	if filepath.Base(clean) == FrontDir {
		return filepath.Dir(clean)
	}
	return clean
}

func validLineageSeat(name string) bool {
	return name != "" && name != "." && name != ".." && SeatName.MatchString(name)
}

func lineageTarget(global, name string) string {
	path := filepath.Join(global, ".state", "actors.json")
	if resolved, err := filepath.EvalSymlinks(path); err == nil {
		path = resolved
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		return ""
	}
	var doc struct {
		ByName map[string]string `json:"by_name"`
		Actors map[string]struct {
			CanonicalName string `json:"canonical_name"`
		} `json:"actors"`
	}
	if json.Unmarshal(raw, &doc) != nil {
		return ""
	}
	low := strings.ToLower(name)
	for k, aid := range doc.ByName {
		if strings.ToLower(k) == low {
			if actor, ok := doc.Actors[aid]; ok {
				return actor.CanonicalName
			}
			return ""
		}
	}
	return ""
}

// renamedMark matches Rust's fleetd_seats::record::RENAMED_MARK.
const renamedMark = ".renamed-to"

// holdsLiveSeatRecord mirrors fleetd_seats::record::Register::peek_map: true if a real
// seat record still stands under name or cannot be read safely (fail-closed).
func holdsLiveSeatRecord(global, name string) bool {
	if !validLineageSeat(name) {
		return false
	}
	recPath := filepath.Join(global, FrontDir, "seats", name+".json")
	raw, err := os.ReadFile(recPath)
	if err == nil {
		var rec map[string]any
		if json.Unmarshal(raw, &rec) != nil {
			return true
		}
		return !isRenamedStub(name, rec)
	}
	if !errors.Is(err, fs.ErrNotExist) {
		return true
	}
	legacyDir := filepath.Join(global, "seats", name)
	if _, err := os.Stat(filepath.Join(legacyDir, renamedMark)); err == nil {
		return false
	}
	legacy := filepath.Join(legacyDir, "spawn.json")
	if _, err := os.Stat(legacy); err == nil {
		return true
	} else if !errors.Is(err, fs.ErrNotExist) {
		return true
	}
	return false
}

func isRenamedStub(name string, rec map[string]any) bool {
	dir, _ := rec["directory"].(string)
	if dir == "" || rec["imported_from"] == nil || filepath.Base(dir) != name {
		return false
	}
	mark, err := os.ReadFile(filepath.Join(dir, renamedMark))
	if err != nil {
		return false
	}
	to := strings.TrimSpace(string(mark))
	return to != "" && !strings.EqualFold(to, name)
}
