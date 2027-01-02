package main

import (
	"errors"
	"os"
	"path/filepath"
	"strings"
	"syscall"

	"github.com/akapug/fleet/client/internal/envhome"
	"github.com/akapug/fleet/client/internal/ownkey"
)

// Every other fleet call starts on the client its seat runs now: its pin's when it is held (followPin, route.go), else the
// selected release's. A wait starts once and then parks for hours, so a release used to leave it on the client it started
// with. Now the wait says which release it runs (chatWaitRelease, in chat.wait's `client`), a fleetd of another release
// answers `moved` with the release the seat belongs on (its own, or the one a move named), and the wait execs that
// release's client in place: the same process, the same stdout, the same words. Its position is the cursor fleetd keeps on
// disk, so the new client's first call rings what came meanwhile, once. No one asks for it per seat: the wait's first call
// to the new front is the ask.
//
// The estate is the truth, never fleetd's word alone: the wait carries only onto the release its own front-seats/<seat>
// link names, or, with no pin, the one `front` (`live` where there is none) selects, and only when that is the release fleetd named.

// chatWaitRelease is the release this client runs from, by its directory name under an estate's releases/, or "" when it
// runs from no estate (a build run where it was made). fleetd answers `moved` only to a wait that names one.
func chatWaitRelease() string {
	release, err := ownRelease()
	if err != nil || filepath.Base(filepath.Dir(release)) != "releases" {
		return ""
	}
	return filepath.Base(release)
}

// carryBinary is the client a wait of one of `seats` (the names it could be pinned under, first found wins) carries onto
// when fleetd says the seat belongs on release `to`, or why it can't: this client runs from no estate, the seat's pin (or,
// with no pin, `front`) names another release than fleetd did or this very one, or no client is there.
func carryBinary(release string, seats []string, to string) (string, string) {
	if filepath.Base(filepath.Dir(release)) != "releases" {
		return "", "this client runs from no estate's releases/"
	}
	root := filepath.Dir(filepath.Dir(release))
	global, _ := envhome.GlobalDir()
	link, what := filepath.Join(root, "front"), "front"
	if _, err := os.Readlink(link); errors.Is(err, os.ErrNotExist) {
		link, what = filepath.Join(root, "live"), "live"
	}
	for _, rawSeat := range seats {
		candidates := []string{rawSeat}
		if resolved := ownkey.CurrentName(global, rawSeat); resolved != rawSeat {
			candidates = []string{resolved, rawSeat}
		}
		found := false
		for _, seat := range candidates {
			if seat == "" || strings.ContainsAny(seat, "/\x00") || seat == "." || seat == ".." {
				continue
			}
			pin := filepath.Join(root, "front-seats", seat)
			_, err := os.Readlink(pin)
			if err == nil {
				link, what = pin, "the pin"
				found = true
				break
			}
			if !errors.Is(err, os.ErrNotExist) {
				// A pin that is there and won't read is never "no pin" (route.go pinTarget): the wait stays where it is.
				return "", "the pin " + pin + " is not a link: " + err.Error()
			}
		}
		if found {
			break
		}
	}
	raw, err := os.Readlink(link)
	if err != nil {
		return "", "no pin for this seat and no front or live under " + root
	}
	named := filepath.Clean(filepath.Join(filepath.Dir(link), raw))
	if filepath.Dir(named) != filepath.Join(root, "releases") {
		return "", what + " " + link + " names no release of this estate"
	}
	if filepath.Base(named) != to {
		return "", what + " " + link + " names " + filepath.Base(named) + ", not " + to
	}
	if named == filepath.Clean(release) {
		return "", "this wait already runs " + to
	}
	binary := filepath.Join(named, "bin", "fleetc")
	if info, err := os.Stat(binary); err != nil || !info.Mode().IsRegular() || info.Mode()&0o111 == 0 {
		return "", "no client at " + binary
	}
	return binary, ""
}

// chatWaitCarry execs this wait onto release `to`, with the words it was started with. It returns only when it could not,
// with why: the wait holds on and asks again (runChatWait), and ends NOT ARMED once the carry window passes.
func chatWaitCarry(seat, to string) string {
	release, err := ownRelease()
	if err != nil {
		return "cannot read which release this is: " + err.Error()
	}
	binary, why := carryBinary(release, []string{ownkey.CurrentSeatEnv(), seat}, to)
	if why != "" {
		return why
	}
	return syscall.Exec(binary, os.Args, os.Environ()).Error()
}
