package main

import (
	"errors"
	"strings"

	"github.com/akapug/fleet/client/internal/seatkey"
)

// helpKeyError is why a help ask cannot be signed, nil when it can: no key is named, or the named one does not load. Help
// changes nothing, so an ask that cannot be signed is answered here from the catalog instead of refused.
func helpKeyError() error {
	path := chatKeyPath("")
	if path == "" {
		return errors.New("No seat key is named (set FLEETD_KEY_FILE).")
	}
	_, err := seatkey.Load(path)
	return err
}

// unkeyedHelp ends a catalog summary with what gets the reader the whole usage, in place of the builder's own note.
func unkeyedHelp(page string, why error) string {
	lead, _, _ := strings.Cut(page, "Catalog summary only:")
	return lead + "The full usage comes from the running server. " + why.Error() + "\n"
}
