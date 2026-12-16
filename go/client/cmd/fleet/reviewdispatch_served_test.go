package main

import (
	"slices"
	"strings"
	"testing"
)

// F6: `fab dispatch` is core. Every review-dispatch spelling main serves routes `new` to its owner verb on the fleet
// socket (owner.run), exactly as main serves it, and none resolves onto the compat transport that answered it as
// retired. tests/fleetd/test_review_dispatch_served.py drives each verb end to end; this is the client half.
func TestReviewDispatchSpellingsRouteToTheirOwnerVerb(t *testing.T) {
	served := map[string]string{
		"fab dispatch": "fab dispatch", "fab dispatch send": "fab dispatch", "fab dispatch add": "fab dispatch",
		"fab dispatch verdict": "fab dispatch", "fab dispatch list": "fab dispatch", "fab dispatch show": "fab dispatch",
		"fab dispatch cancel": "fab dispatch", "fab dispatch melds": "fab dispatch", "fab dispatch weekly": "fab dispatch",
		"fab review done": "fab review", "fab owed": "fab owed", "fab preread": "fab preread",
	}
	table := shippedTable(t)
	for spelling, owner := range served {
		if target, ok := table.Aliases[spelling]; ok && len(target) >= 3 && slices.Equal(target[:3], []string{"fleet", "q", "compat"}) {
			t.Errorf("%s aliases onto the compat transport %v: it would answer as retired", spelling, target)
		}
		verb, route := table.route("fab", strings.Fields(spelling)[1:])
		if verb != owner || route != routeNew {
			t.Errorf("%s routes to %q (%q), want %q new", spelling, verb, route, owner)
		}
		if _, ok := routeHandlers[owner]; !ok {
			t.Errorf("%s has no handler in this client", owner)
		}
	}
	for _, word := range []string{"dispatch", "review", "owed", "preread"} {
		if got := table.Aliases["fleet "+word]; !slices.Equal(got, []string{"fab", word}) {
			t.Errorf("fleet %s aliases to %v, want [fab %s]", word, got, word)
		}
	}
}
