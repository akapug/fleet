package fabd

import (
	"fmt"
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

// FormatSameAddressPair writes one word of projects.same_address — OLD=NEW — from two repository addresses, and says why
// it cannot. Each side is trimmed of surrounding space and normalized the way NormalizeRemote writes it (no https://, no
// user, no .git at the end, lower case), so the pair reads the same way sameAddressOf reads a stored word. A side that is
// empty or no full address, and a pair whose two sides name one address, is refused; the answer is the word itself.
func FormatSameAddressPair(oldRepo, newRepo string) (string, error) {
	old, err := addressSide(oldRepo)
	if err != nil {
		return "", err
	}
	renamed, err := addressSide(newRepo)
	if err != nil {
		return "", err
	}
	if old == renamed {
		return "", fmt.Errorf("both sides are the same address: %s", old)
	}
	return old + "=" + renamed, nil
}

// addressSide is one side of a pair, normalized to a full address, or why it is not. A scheme is stripped first so a
// user@ never trips the SCP rewrite of NormalizeRemote; an empty host and embedded credentials are refused before
// NormalizeRemote could silently drop them. The answer is NormalizeRemote's own output, so fullAddress accepts it as it is.
func addressSide(side string) (string, error) {
	low := strings.ToLower(strings.TrimSpace(side))
	if low == "" {
		return "", fmt.Errorf("an address is empty")
	}
	if remoteScheme.MatchString(low) {
		low = remoteScheme.ReplaceAllString(low, "")
		if strings.HasPrefix(low, "/") {
			return "", fmt.Errorf("%q has an empty host", side)
		}
	}
	if strings.Contains(low, "@") {
		return "", fmt.Errorf("%q has embedded credentials", side)
	}
	normalized := NormalizeRemote(low)
	if normalized == "" || !fullAddress(normalized) {
		return "", fmt.Errorf("%q is no full address (HOST/OWNER/NAME, or the whole path of a folder)", side)
	}
	return normalized, nil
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
