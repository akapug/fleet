package fabd

import (
	"regexp"
	"strings"
	"unicode"

	"github.com/akapug/fleet/client/internal/fabsettings"
)

// SameAddress is what the fleet setting projects.same_address says: by a new address, the one before it. A repository
// that gets a new name stays the project it was. The rule is rust/crates/fleetd-infra/src/same_address.rs's, and both are
// held to testdata/same-address.json.
type SameAddress map[string]string

const sameAddressKey = "projects.same_address"

// notInAddress is what no address of the setting holds: a user, a pattern, a second pair.
var notInAddress = regexp.MustCompile(`[@*?=\\]`)

// sameAddressOf reads the words. One that is no two full addresses says nothing; the first word on a new address counts,
// and none that closes a ring: an address has one project.
func sameAddressOf(words []string) SameAddress {
	known := SameAddress{}
	for _, word := range words {
		old, renamed, ok := strings.Cut(word, "=")
		old, renamed = strings.ToLower(old), strings.ToLower(renamed)
		if !ok || old == renamed || !fullAddress(old) || !fullAddress(renamed) {
			continue
		}
		if _, taken := known[renamed]; !taken && known.First(old) != renamed {
			known[renamed] = old
		}
	}
	return known
}

// fullAddress is whether low is written as HOST/OWNER/NAME, or as the whole path of a folder.
func fullAddress(low string) bool {
	parts := strings.Split(strings.TrimLeft(low, "/"), "/")
	for _, part := range parts {
		if part == "" || part == "." || part == ".." {
			return false
		}
	}
	odd := func(r rune) bool { return unicode.IsSpace(r) || unicode.IsControl(r) }
	return (strings.HasPrefix(low, "/") || len(parts) > 2) && !notInAddress.MatchString(low) &&
		!strings.ContainsFunc(low, odd) && NormalizeRemote(low) == low
}

// First is the first address of the project that has this one, which must be normalized; one no word names is its own.
func (s SameAddress) First(address string) string {
	for old, ok := s[address]; ok; old, ok = s[address] {
		address = old
	}
	return address
}

// SameAddresses reads the setting of this fleet. A computer without it, or whose settings do not read, has none.
func SameAddresses() SameAddress {
	got, err := fleetSettings([]string{sameAddressKey})
	if err != nil {
		return nil
	}
	list, ok := got[sameAddressKey].([]any)
	if !ok {
		list, _ = fabsettings.ResolveWordsDelta(nil, got[sameAddressKey])
	}
	var words []string
	for _, v := range list {
		if word, ok := v.(string); ok {
			words = append(words, word)
		}
	}
	return sameAddressOf(words)
}
