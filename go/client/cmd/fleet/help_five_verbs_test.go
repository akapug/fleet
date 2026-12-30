package main

import (
	"strings"
	"testing"
)

func TestFiveVerbsAnswerHelpLocally(t *testing.T) {
	verbs := []string{
		"fleet session doctor",
		"fleet store doctor",
		"fleet stale sweep",
		"fleet offpeak",
		"fleet landproj",
	}
	for _, verb := range verbs {
		usage := localUsage(verb)
		if usage == "" {
			t.Errorf("localUsage(%q) is empty: its --help would reach a service that reads --help as an argument", verb)
			continue
		}
		if !strings.HasPrefix(usage, "usage: ") {
			t.Errorf("localUsage(%q) does not start with 'usage: ': %q", verb, usage)
		}
		if !strings.HasSuffix(strings.TrimSpace(usage), "Help is local.") {
			t.Errorf("localUsage(%q) does not end with 'Help is local.': %q", verb, usage)
		}
	}
}
