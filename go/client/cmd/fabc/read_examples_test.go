package main

import (
	"strings"
	"testing"
)

// The help of a read verb shows a line that can be typed as it stands, so a first-time reader sees a call, not a grammar.
func TestHelpOfTheReadsShowsOneThatCanBeTyped(t *testing.T) {
	for verb, page := range map[string]string{"status": statusUsage, "capacity": capacityUsage, "config": configUsage, "input": inputUsage, "log": logHelpText} {
		if !strings.HasPrefix(page, "usage: fab "+verb) || !strings.Contains(page, "example: fab "+verb) {
			t.Errorf("fab %s --help shows no example: %.160s", verb, page)
		}
	}
}
