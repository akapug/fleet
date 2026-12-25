package main

import (
	"strings"
	"testing"
)

func TestMeldSayDashWithNothingIsRefused(t *testing.T) {
	stdout, stderr, rc := runCLI(t, "", "chat", "meld", "--sock", "/no/such.sock", "say", "room", "--marker", "YIELD", "-")
	if rc != 2 {
		t.Fatalf("meld say dash with nothing on stdin: rc %d, want 2\nstdout %q\nstderr %q", rc, stdout, stderr)
	}
	if !strings.Contains(stderr, "standard input") {
		t.Fatalf("meld say dash with nothing on stdin: the refusal must name the form\nstdout %q\nstderr %q", stdout, stderr)
	}
}

// chatMeldDashBody leaves a dash inside a longer say text alone: it is that text, never the stdin form.
func TestDashInsideTextIsThatText(t *testing.T) {
	mixed := chatTransport{rest: []string{"say", "room", "--marker", "YIELD", "-", "still", "text"}}
	chatMeldDashBody(&mixed)
	if len(mixed.rest) != 7 || mixed.rest[6] != "text" {
		t.Fatalf("dash inside say text changed: rest = %v", mixed.rest)
	}
}
