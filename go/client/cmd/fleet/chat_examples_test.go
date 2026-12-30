package main

import (
	"strings"
	"testing"
)

func TestHelpOfEachChatCallShowsOneThatCanBeTyped(t *testing.T) {
	for _, verb := range []string{"ack", "react", "reply", "pending", "search", "rooms", "seats"} {
		page := localUsage("fleet chat " + verb)
		if !strings.HasPrefix(page, "usage: fleet chat "+verb) || !strings.Contains(page, "example: fleet chat "+verb) {
			t.Errorf("fleet chat %s --help shows no example: %.160s", verb, page)
		}
	}
}
