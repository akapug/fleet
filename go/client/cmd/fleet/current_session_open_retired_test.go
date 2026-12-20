package main

import (
	"strings"
	"testing"
)

// No program ever asked for a session with this word, and the front answers its op not_implemented: the client offers no
// word that cannot work. The permission session.open, which doors authorize by, is another thing and stays.
func TestSessionOpenIsNotOffered(t *testing.T) {
	if isDomainVerb("session-open") || strings.Contains(clientUsage, "session-open") {
		t.Fatal("fleetc still offers session-open, which the front cannot serve")
	}
	if !isDomainVerb("session-whoami") || !strings.Contains(clientUsage, "session-whoami") {
		t.Fatal("the control: session-whoami is offered")
	}
}
