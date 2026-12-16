package main

// The three `chat wait` spellings this tree folds refuse by name and teach the one live path (FEATURES.md consolidate rows,
// docs/needs.md need 10). Before this table they were handed back to the old release by serveChatWait, and once chat's writer
// moved here the front refused them as "a second writer" — true, but it named no replacement. The harm a test pins: a seat
// typing an old spelling learns where the live path is, and a false spelling (`--any=false`) is never mistaken for a request.

import (
	"strings"
	"testing"
)

func TestEachFoldedWaitSpellingNamesItsLivePath(t *testing.T) {
	cases := map[string]string{
		"--any":        "use --ambient",
		"--per-row":    "fleet chat read",
		"--on-behalf":  "a room mention",
		"-any":         "use --ambient", // Go's flag package takes one dash too
		"--any=true":   "use --ambient", // a bare boolean's true spelling
		"--any=false":  "use --ambient", // and its false one: this client has no such flag at all
		"--per-row=1":  "fleet chat read",
		"--on-behalf=": "a room mention",
	}
	for arg, want := range cases {
		t.Run(arg, func(t *testing.T) {
			got := chatWaitFoldText([]string{arg})
			flag := "--" + strings.TrimLeft(strings.SplitN(arg, "=", 2)[0], "-")
			if !strings.Contains(got, want) || !strings.HasPrefix(got, "fleet chat wait: "+flag+" is not served here: ") {
				t.Fatalf("%s: want a refusal naming %q, got %q", arg, want, got)
			}
		})
	}
}

func TestALiveSpellingIsNoFold(t *testing.T) {
	for _, args := range [][]string{
		nil, {"--ambient"}, {"--ambient", "--follow"}, {"--seat", "a", "--room", "r"},
		{"--", "--any"},                    // after -- is the positional's text, as Go's flag package reads it
		{"--per-rowder"}, {"--zz-made-up"}, // not this flag
	} {
		if got := chatWaitFoldText(args); got != "" {
			t.Fatalf("%v: a live or unrelated spelling was folded: %q", args, got)
		}
	}
}

func TestTheFrontRefusesAFoldedWaitByItsOwnLine(t *testing.T) {
	client := buildClient(t)
	table := movedTable()
	_, entry := plantPair(t, client, table)
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}
	for _, arg := range []string{"--any", "--per-row", "--on-behalf"} {
		t.Run(arg, func(t *testing.T) {
			out, stderr, code := runEntry(t, t.TempDir(), entry, key, "chat", "wait", arg)
			if code != 2 || out != "" {
				t.Fatalf("%s: want exit 2 and no stdout, got code=%d out=%q err=%q", arg, code, out, stderr)
			}
			want := chatWaitFoldText([]string{arg})
			if !strings.Contains(stderr, want) {
				t.Fatalf("%s: the front refused without the fold's own line: %q (want %q)", arg, stderr, want)
			}
			if strings.Contains(stderr, "second writer") || strings.Contains(stderr, "flag provided but not defined") {
				t.Fatalf("%s: refused as an unknown placement instead of naming its live path: %q", arg, stderr)
			}
		})
	}
}

func TestTheLiveSpellingReachesTheWaitInstead(t *testing.T) {
	// --ambient is declared, so the wait goes on to its own refusals (no socket, no key) and never the fold's line.
	client := buildClient(t)
	table := movedTable()
	_, entry := plantPair(t, client, table)
	out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "chat", "wait", "--ambient")
	if code != 2 || out != "" || strings.Contains(stderr, "is not served here") ||
		(!strings.Contains(stderr, "no fleetd socket path") && !strings.Contains(stderr, "no seat key")) {
		t.Fatalf("--ambient did not reach the wait's own refusal: code=%d out=%q err=%q", code, out, stderr)
	}
}
