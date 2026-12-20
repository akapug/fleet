package main

import (
	"testing"
)

func TestALandIsAskedForUntilTheServiceAnswersWithOneAttempt(t *testing.T) {
	running := map[string]any{"ok": false, "error": "handler_deadline"}
	done := map[string]any{"ok": true, "data": map[string]any{"lines": []string{}, "notes": []string{"LANDED 0123456789ab on origin/main (base ba9876543210)"}, "rc": 0}}
	answers := []map[string]any{running, running, running, running, running, done}
	path, requests := attemptFront(t, answers)
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	answer, err := landServiceCall(path, []string{"land", "--apply"})
	if err != nil {
		t.Fatal(err)
	}
	if answer.RC != 0 || len(answer.Notes) != 1 {
		t.Fatalf("the land's answer was %+v", answer)
	}
	var attempt any
	for i := range answers {
		req := <-requests
		if req["op"] != "cli.run" {
			t.Fatalf("try %d asked %v, not cli.run", i, req["op"])
		}
		if i == 0 {
			attempt = req["attempt"]
			if id, _ := attempt.(string); len(id) != 32 {
				t.Fatalf("the land carried attempt %v", attempt)
			}
		} else if req["attempt"] != attempt {
			t.Fatalf("try %d carried attempt %v, the land's is %v: a second land would start", i, req["attempt"], attempt)
		}
	}
}

// Any other refusal ends the wait at once: it is the service's answer, not a land still running.
func TestALandServiceRefusalIsNotWaitedOut(t *testing.T) {
	path, _ := attemptFront(t, []map[string]any{{"ok": false, "error": "unknown_verb", "message": "no land duty"}})
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	if _, err := landServiceCall(path, []string{"land"}); err == nil {
		t.Fatal("a refusal read as a land's answer")
	}
}

// fleet land check, revert, withdraw and batch are the service's, with every flag they take (--json, --all, --apply, --repo): no lander
// process in the caller.
func TestLandCheckGoesToTheService(t *testing.T) {
	for _, args := range [][]string{{"check"}, {"check", "--json"}, {"check", "--all", "--repo", "x"}, {"revert", "abc", "--because", "x", "--apply", "--json"}, {"withdraw", "abc", "--because", "x", "--json"}, {"batch", "lane/a", "lane/b", "--apply", "--json"}, {"on-main", "abc", "--commit", "c", "--files", "a.txt", "--json"}, {"on-main", "abc", "--withdraw", "--because", "x"}} {
		if !landServiceServes(args) {
			t.Fatalf("%v went to the release's lander", args)
		}
	}
	if landServiceServes([]string{"report"}) || landServiceServes([]string{"--json"}) {
		t.Fatal("report or a --json land left the release's lander")
	}
}
