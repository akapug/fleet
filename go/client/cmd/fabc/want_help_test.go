package main

import (
	"strings"
	"testing"
)

// want and wake begin their help with their own call: the shared `fab maint|node|book|...|want NODE`
// line names a call that does not work for them (want takes LABEL CORES, wake HOST).
func TestHelpOfWantAndWakeBeginsWithItsOwnCall(t *testing.T) {
	for name, first := range map[string]string{"want": "usage: fab want LABEL CORES", "wake": "usage: fab wake HOST"} {
		page := scopedSharedHelp(name)
		if !strings.HasPrefix(page, first) || strings.Contains(page, "maint|node|book") || !strings.Contains(page, "example: fab "+name+" ") {
			t.Errorf("%s: %s", name, page)
		}
	}
}
