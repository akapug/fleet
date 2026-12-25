package main

import (
	"strings"
	"testing"
)

// A change that cannot be taken back goes in by a person's word: no agent's shell gives it, and nothing but yes is one.
func TestOnlyAPersonAtATerminalSaysYesToALanding(t *testing.T) {
	global, _ := ownerRig(t)
	q := landQuestion{Code: "c", Text: "deletes/users.sql"}
	for _, mark := range agentMarks {
		if notAPersons(loginSession, global, envOf(map[string]string{mark: "x"}), true) == "" {
			t.Errorf("%s set: taken for a person", mark)
		}
	}
	if notAPersons(loginSession, global, envOf(nil), false) == "" || notAPersons(loginSession, global, envOf(nil), true) != "" {
		t.Error("a terminal tells")
	}
	var out strings.Builder
	if why := landAsk(q, "it has no terminal", strings.NewReader("yes\n"), &out); why == "" || out.Len() != 0 {
		t.Errorf("no person was there, and it asked or took a yes: %q %q", why, out.String())
	}
	for said, taken := range map[string]bool{"yes\n": true, " YES \n": true, "y\n": false, "\n": false, "": false, "no\n": false, "yes please\n": false} {
		if got := landAsk(q, "", strings.NewReader(said), &out) == ""; got != taken {
			t.Errorf("%q: taken is %v", said, got)
		}
	}
	if !strings.Contains(out.String(), q.Text) {
		t.Error("the files are shown")
	}
}
