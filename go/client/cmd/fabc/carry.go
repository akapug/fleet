package main

import (
	"regexp"
	"strings"
)

// carrierRe is the old runner's `--ref +COMMIT:REF` (the `+` optional): a full commit id and a ref under refs/.
var carrierRe = regexp.MustCompile(`\A\+?([0-9a-f]{40}|[0-9a-f]{64}):(refs/[A-Za-z0-9/_.-]+)\z`)

// carrierRef splits a carrier --ref; ok false for any other --ref, which still names the commit to test.
func carrierRef(ref string) (commit, dst string, ok bool) {
	m := carrierRe.FindStringSubmatch(ref)
	if m == nil || strings.Contains(m[2], "..") || strings.HasSuffix(m[2], ".lock") || strings.HasSuffix(m[2], "/") {
		return "", "", false
	}
	return m[1], m[2], true
}
