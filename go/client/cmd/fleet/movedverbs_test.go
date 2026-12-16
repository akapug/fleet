package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"runtime"
	"strings"
	"sync"
	"testing"
)

// movedSpellings are verbs the one-writer cutover took off gen 1 (fleet/g1verbs), each spelled as a seat types it, with
// arguments. TestNoVerbExecsOutsideTheRelease walks them beside every spelling the shipped table names.
var movedSpellings = [][]string{
	{"decide", "list"},
	{"decide", "show", "abcd1234"},
	{"asks", "list"},
	{"away", "status"},
	{"back"},
	{"whoami"},
	{"note", "list"},
	{"chat", "seats"},
	{"chat", "seats", "--all"},
	{"chat", "roster"},
	{"telegram", "status"},
	{"notify", "push", "--dry-run", "--title", "test"},
	{"proxywatch", "proof", "grok"},
	{"proxywatch"},
	{"proxywatch", "--json"},
	{"proxywatch", "vendor-reset", "show"},
	{"proxywatch", "--post"},
	{"beacons"},
	{"beacons", "--seat", "grok", "--json"},
	{"beacons", "--post"},
	{"culture", "check"},
	{"costprobe"},
	{"transcript", "abcdef12", "--limit", "3"},
	{"projects", "move", "dev", "/home/u/dev2"},
	{"elder", "0123abc"},
	{"elder", "0123abc", "--bogus"},
	{"fixedtext"},
	{"fixedtext", "--json"},
	{"store", "backup"},
	{"accounts", "set", "hf", "--vendor", "huggingface"},
	{"accounts", "seed", "--apply"},
	{"harness", "worktree-panes", "/home/u/dev-wt/lane"},
	{"harness", "seat-home-claims", "/home/u/dev"},
	{"harness"},
	{"precompute", "refresh", "--due"},
	{"precompute", "status"},
	{"landproj", "--tick"},
	{"landproj", "--status"},
	{"offpeak", "--json"},
	{"offpeak", "--apply"},
	{"autoswitch", "--dry-run"},
	{"autoswitch", "--dry-run", "--assume-pct", "100"},
	// The capacity roster and the longtail certification door (fleetd/burnroster.py): served by the burn word, never gen 1.
	{"burn", "roster"},
	{"burn", "roster", "--json"},
	{"burn", "certify", "kimi1", "--until", "24h", "evidence"},
	{"burn", "certify", "kimi1", "--revoke", "note"},
	// The rest of `fleet seat` (fleetd/seats/seatwords.py): served, answered by name, or the usage; an unknown word too.
	{"seat", "resume-turn", "--show", "0123456789abcdef"},
	{"seat", "boot-brief", "--rearm"},
	{"seat", "remint", "seat-a"},
	{"seat", "identity-status", "--json"},
	{"seat", "shout", "--need", "x"},
	{"seat", "availability", "seat-a"},
	{"seat", "doctor", "seat-a"},
	{"seat", "board"},
	{"seat", "key", "seat-a", "--apply"},
	{"seat", "mood", "rank"},
	{"seat", "frobnicate"},
	{"seat", "rehome", "seat-a"},
	{"seat"},
}

// TestNoVerbExecsOutsideTheRelease is the cut's guard, run where it can't be fooled: every spelling the shipped table names
// (each route, each not-yet row, its help ask, and the seat spellings above), driven through the built front over a planted
// release whose tripwire sibling prints "old ..." and exits 7, with no fleetd. No call may reach the sibling, and each
// not-yet spelling answers its one line, exit 2 (stdout, exit 0, for a help ask).
func TestNoVerbExecsOutsideTheRelease(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var table map[string]any
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	if _, paired := table["old_release"]; paired {
		t.Fatal("routes.json names an old_release: the cut has none (scripts/cut.py --apply)")
	}
	shipped := shippedTable(t)
	estate, entry := plantPair(t, buildClient(t), table)
	fab := filepath.Join(filepath.Dir(entry), "fab")
	tripwire := filepath.Join(estate, "releases", testOld, "bin", "fleet")
	if out, _, code := runEntry(t, t.TempDir(), tripwire, nil, "x"); !ranTripwire(out, code) {
		t.Fatalf("control: the tripwire did not trip (out %q code %d): this walk would prove nothing", out, code)
	}
	type call struct {
		args    []string
		product string
		notYet  string
	}
	var calls []call
	add := func(spelling, notYet string, help bool) {
		words := strings.Fields(spelling)
		if words[0] == "lab" {
			return // lab has its own front, walked in lab_test.go
		}
		calls = append(calls, call{words[1:], words[0], notYet})
		if help {
			calls = append(calls, call{append(words[1:], "--help"), words[0], notYet})
		}
	}
	for verb := range shipped.Routes {
		if _, script := shipped.Scripts[verb]; !script { // a release script runs in the caller's process: lander tests
			add(verb, "", true)
		}
	}
	bare := map[string]bool{}
	for _, domain := range shipped.Domains {
		if domain.Bare != "" {
			bare[domain.Prefix] = true
		}
	}
	for spelling := range shipped.NotYet {
		verb, flags := keptSpelling(spelling)
		if len(flags) == 0 && bare[spelling] {
			// The prefix alone is its domain's bare verb, served; any other word under it is not yet.
			add(spelling+" zz-sub", spelling, false)
		} else if len(flags) == 0 {
			add(spelling, spelling, true)
		} else {
			// A flag spelling of a served verb: its help is the verb's own usage, so only the call itself is walked.
			add(verb+" "+flags[0]+" x", verb+" "+flags[0], false)
		}
	}
	for _, args := range movedSpellings {
		calls = append(calls, call{args, "fleet", ""})
	}
	if len(calls) < 400 {
		t.Fatalf("walked %d calls: routes.json did not load", len(calls))
	}
	// Each call has a home of its own and reads nothing another writes, so the walk runs one call per core the test has:
	// one at a time it was 450 front execs end to end, 176 s of the keeper's slowest module (11-12).
	work := make(chan call)
	var wg sync.WaitGroup
	for range max(1, runtime.GOMAXPROCS(0)) {
		wg.Add(1)
		go func() {
			defer wg.Done()
			for c := range work {
				bin := entry
				if c.product == "fab" {
					bin = fab
				}
				home := t.TempDir()
				name := c.product + " " + strings.Join(c.args, " ")
				out, stderr, code, err := entryRun(home, bin, []string{"FLEETD_SOCK=" + filepath.Join(home, "absent.sock")}, c.args...)
				if err != nil {
					t.Errorf("%s: %v", name, err)
					continue
				}
				if ranTripwire(out, code) {
					t.Errorf("%s ran outside the release: code %d out %q stderr %q", name, code, out, stderr)
				}
				// Help is answered inside the release (its own usage, or the not-yet line on stdout); the call itself is
				// what must answer the not-yet line.
				successor := shipped.NotYet[c.notYet].Successor
				if c.notYet != "" && !asksHelp(c.args) && c.args[len(c.args)-1] != "help" &&
					!answeredNotYetWith(out, stderr, code, c.notYet, successor) {
					t.Errorf("%s: want %q, got code %d out %q stderr %q", name, notYetAnswer(c.notYet, successor), code, out, stderr)
				}
			}
		}()
	}
	for _, c := range calls {
		work <- c
	}
	close(work)
	wg.Wait()
}

// Retired spellings are absent, so the front never advertises a phantom port.
func TestRetiredSpellingsHaveNoPhantomRoute(t *testing.T) {
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var table routeTable
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct {
		product string
		words   []string
	}{
		{"fleet", []string{"goalloop"}}, {"fab", []string{"owed-push"}}, {"fab", []string{"dispatch"}},
	} {
		if table.notYetSpelling(c.product, c.words) {
			t.Fatal("retired spelling advertised", c)
		}
	}
}
