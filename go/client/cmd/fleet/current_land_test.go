package main

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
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
	for _, args := range [][]string{{"check"}, {"check", "--json"}, {"check", "--all", "--repo", "x"}, {"revert", "abc", "--because", "x", "--apply", "--json"}, {"withdraw", "abc", "--because", "x", "--json"}, {"batch", "lane/a", "lane/b", "--apply", "--json"}, {"on-main", "abc", "--commit", "c", "--files", "a.txt", "--json"}, {"on-main", "abc", "--withdraw", "--because", "x"}, {"report", "--json"}, {"trains", "--last", "3"}} {
		if !landServiceServes(args) {
			t.Fatalf("%v went to the release's lander", args)
		}
	}
	if landServiceServes([]string{"help"}) || landServiceServes([]string{"--json"}) {
		t.Fatal("a help ask or a --json land went to the service")
	}
}

func TestALandWhoseFrontGoesAwayIsAskedOfTheNextFront(t *testing.T) {
	answers := []map[string]any{
		{"drop": true},
		{"ok": false, "error": "authentication_required", "detail": "starting"},
		{"ok": true, "data": map[string]any{"lines": []string{"landed 502d1b6db8 on main"}, "notes": []string{}, "rc": 0}},
	}
	path, requests := attemptFront(t, answers)
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	t.Setenv("FLEETD_SOCK", path)
	if out := serveLandService([]string{"enter"}, routeCall{verb: "fleet land", socket: path}); out.exit != 0 {
		t.Fatalf("the change is on main and the exit was %d", out.exit)
	}
	if len(requests) != len(answers) {
		t.Fatalf("asked %d times, want %d", len(requests), len(answers))
	}
}

// An undo asked twice could take out the next landing of its lane: it is sent once, and the log of the landings says the rest.
func TestAnUndoWhoseFrontGoesAwayIsReadFromTheLogAndNeverSentAgain(t *testing.T) {
	path, requests := attemptFront(t, []map[string]any{{"drop": true}, {"ok": true, "data": map[string]any{"rc": 7}}})
	home := t.TempDir()
	t.Setenv("FLEET_HOME", home)
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	t.Setenv("FLEETD_SOCK", path)
	log := filepath.Join(home, "_global", "land", "toy.jsonl")
	row := func(why, change string) string {
		return `{"seq":1,"at_ms":1,"event":{"taken_out":{"change":"` + change + `","commit":"91545c8a24","because":{"word":{"by":"s","why":"` + why + `"}}}}}` + "\n"
	}
	if err := os.MkdirAll(filepath.Dir(log), 0o700); err != nil {
		t.Fatal(err)
	}
	// An older undo with the very same words is not this one's answer.
	if err := os.WriteFile(log, []byte(row("it broke it", "lane/older")), 0o600); err != nil {
		t.Fatal(err)
	}
	go func() {
		time.Sleep(500 * time.Millisecond)
		if f, err := os.OpenFile(log, os.O_APPEND|os.O_WRONLY, 0); err == nil {
			f.WriteString(row("another", "lane/b") + row("it broke it", "lane/a"))
			f.Close()
		}
	}()
	if out := serveLandService([]string{"undo", "lane/a", "it", "broke", "it"}, routeCall{verb: "fleet land", socket: path}); out.exit != 0 {
		t.Fatalf("the change is out and the exit was %d", out.exit)
	}
	if len(requests) != 1 {
		t.Fatalf("the undo was sent %d times", len(requests))
	}
	// Match next_undo and plain_undo: only the words after the first -- are literal.
	lostFor := landLostFor
	landLostFor = 0
	t.Cleanup(func() { landLostFor = lostFor })
	if err := os.WriteFile(log, []byte(row("it broke it", "lane/a")+row("it --read-first --repo here -- broke", "lane/b")), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, args := range [][]string{
		{"--read-first", "lane/a", "it", "broke", "it"},
		{"lane/a", "--read-first", "it", "--repo", "here", "broke", "it"},
		{"lane/a", "it", "broke", "it", "--read-first"},
		{"--repo", "here", "lane/b", "it", "--", "--read-first", "--repo", "here", "--", "broke"},
	} {
		if got := landUndone(args, map[string]int64{log: 0}); got == "" {
			t.Errorf("lost the logged undo for %q", args)
		}
	}
}

// Where no front comes back the answer is "no answer yet", with its own exit code, and never the old service's words.
func TestALandNobodyAnswersIsNoRefusal(t *testing.T) {
	lostFor, pause := landLostFor, landLostPause
	landLostFor, landLostPause = 200*time.Millisecond, 20*time.Millisecond
	t.Cleanup(func() { landLostFor, landLostPause = lostFor, pause })
	t.Setenv("FLEET_HOME", t.TempDir())
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))
	for _, args := range [][]string{{"enter"}, {"read", "abcdef1"}, {"undo", "lane/a", "why"}} {
		drops := make([]map[string]any, 50)
		for i := range drops {
			drops[i] = map[string]any{"drop": true}
		}
		path, requests := attemptFront(t, drops)
		t.Setenv("FLEETD_SOCK", path)
		if out := serveLandService(args, routeCall{verb: "fleet land", socket: path}); out.exit != 3 {
			t.Fatalf("%v: exit %d, want 3", args, out.exit)
		}
		if n := len(requests); (args[0] == "undo") != (n == 1) {
			t.Fatalf("%v was sent %d times", args, n)
		}
		said := (&landLost{word: args[0], err: os.ErrClosed}).say()
		if !strings.Contains(said, "no answer yet: ") || strings.Contains(said, "REFUSED") || strings.Contains(said, "land report") {
			t.Fatalf("%v says %q", args, said)
		}
	}
}

func TestALandEnterWaitsOutNoAnswerYetAndKeepsBecause(t *testing.T) {
	wait := landEnterWait
	landEnterWait = 200 * time.Millisecond
	t.Cleanup(func() { landEnterWait = wait })
	t.Setenv("FLEETD_KEY_FILE", writeSeatKey(t))

	notYet := map[string]any{"ok": true, "data": map[string]any{"lines": []string{}, "notes": []string{"fleet land enter: no answer yet: waiting on types"}, "rc": 3}}
	landed := map[string]any{"ok": true, "data": map[string]any{"lines": []string{"landed 502d1b6db8 on main"}, "notes": []string{}, "rc": 0}}
	path, requests := attemptFront(t, []map[string]any{notYet, notYet, landed})
	t.Setenv("FLEETD_SOCK", path)

	oldErr := os.Stderr
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	os.Stderr = w
	out := serveLandService([]string{"enter", "--because", "asked by fleet-demotc-qwen-2"}, routeCall{verb: "fleet land", socket: path})
	w.Close()
	os.Stderr = oldErr
	var stderrBuf [4096]byte
	n, _ := r.Read(stderrBuf[:])
	r.Close()
	stderr := string(stderrBuf[:n])

	if out.exit != 0 {
		t.Fatalf("exit %d, want 0 (stderr=%q)", out.exit, stderr)
	}
	if len(requests) != 3 {
		t.Fatalf("asked %d times, want 3", len(requests))
	}
	if got := strings.Count(stderr, "still working, I wait up to 100 s"); got != 1 {
		t.Fatalf("wait notice count %d, want 1 (stderr=%q)", got, stderr)
	}
	seenAttempts := map[string]bool{}
	for i := 0; i < 3; i++ {
		req := <-requests
		id, _ := req["attempt"].(string)
		if len(id) != 32 || seenAttempts[id] {
			t.Fatalf("try %d attempt %q not fresh (seen=%v)", i, id, seenAttempts)
		}
		seenAttempts[id] = true
		words, _ := req["words"].([]any)
		joined := ""
		for _, word := range words {
			joined += " " + word.(string)
		}
		if !strings.Contains(joined, "--because asked by fleet-demotc-qwen-2") {
			t.Fatalf("try %d lost --because: %v", i, words)
		}
	}

	// --dry never retries "no answer yet".
	dryPath, dryReqs := attemptFront(t, []map[string]any{notYet, landed})
	t.Setenv("FLEETD_SOCK", dryPath)
	if dryOut := serveLandService([]string{"enter", "--dry"}, routeCall{verb: "fleet land", socket: dryPath}); dryOut.exit != 3 {
		t.Fatalf("--dry exit %d, want 3", dryOut.exit)
	}
	if len(dryReqs) != 1 {
		t.Fatalf("--dry asked %d times, want 1", len(dryReqs))
	}
}
