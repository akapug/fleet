package main

import (
	"strings"
	"testing"
)

func TestTheHelpPageNamesNoSeatWordThatIsNoVerb(t *testing.T) {
	table, release := shippedTable(t), t.TempDir()
	page := productHelp(table, release, "fleet")
	for _, word := range []string{"families", "fleet-home", "handoff", "identity-enforce", "identity-enroll", "identity-revoke", "idle-dispatch", "info", "pane", "remint", "runtime", "shout", "show", "smoke", "usage", "wake"} {
		if strings.Contains(page, "  fleet seat "+word+"\n") {
			t.Errorf("fleet --help lists %q, which answers: not in 0.1 as its own verb", "fleet seat "+word)
		}
	}
	for _, word := range []string{"where", "state", "helpers"} {
		if !strings.Contains(page, "  fleet seat "+word+"\n") {
			t.Errorf("fleet --help lost the served verb %q", word)
		}
	}
}
