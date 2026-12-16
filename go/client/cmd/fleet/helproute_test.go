package main

// fleet/naive5: `X --help` on a moved verb said "has not moved" while bare `X` printed a full usage,
// so a newcomer gave up on a command that works. These pin the cure: a help flag never changes the
// writer a verb reaches, and every verb this client parses itself answers its own help.

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"slices"
	"strings"
	"testing"
)

func shippedTable(t *testing.T) *routeTable {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var table routeTable
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	return &table
}

// doorOf is runRouted's decision for argv, after local usage: the same three calls in the same order.
func doorOf(table *routeTable, product string, args []string) string {
	args = table.spelledOut(product, args)
	verb, route := table.route(product, args)
	return verb + " -> " + table.door(product, verb, route, args)
}

func TestHelpReachesTheBareVerbsWriter(t *testing.T) {
	shipped := shippedTable(t)
	// The try copy's shape: every verb this client can serve is routed here (scripts/try.py).
	flipped := shippedTable(t)
	for verb := range routeHandlers {
		flipped.Routes[verb] = routeNew
	}
	walked := 0
	for name, table := range map[string]*routeTable{"routes.json": shipped, "every handler routed": flipped} {
		for verb, route := range table.Routes {
			if route != routeNew {
				continue
			}
			words := strings.Fields(verb)
			product, args := words[0], words[1:]
			bare := doorOf(table, product, args)
			for _, help := range []string{"--help", "-h"} {
				got := doorOf(table, product, append(slices.Clone(args), help))
				if got != bare {
					t.Errorf("%s: %q %s reaches %s, bare reaches %s", name, verb, help, got, bare)
				}
			}
			walked++
		}
	}
	if walked < len(routeHandlers) {
		t.Fatalf("walked %d routed verbs: the table did not load the moved verbs", walked)
	}
}

// serviceHelp are the verbs whose service parses their words, help included (fleetd/seats/verbs.py parse,
// ownerops, pauseops, evalstatus, chat.meld's usage, seats/ops.py's gc_verb).
// Every other verb served here is parsed by this client, so it must carry a local
// usage, or its --help would run it or answer nothing.
var serviceHelp = map[string]bool{"fleet chat meld": true, "fleet chat retire-rooms": true, "fleet pause": true, "lab eval": true}

func TestEveryClientParsedVerbAnswersHelp(t *testing.T) {
	for verb := range routeHandlers {
		if serviceHelp[verb] || strings.HasPrefix(verb, "fab ") {
			continue
		}
		if usesService(verb) {
			continue
		}
		if usage := localUsage(verb); !strings.HasPrefix(usage, "usage: ") {
			t.Errorf("%q has no local usage: its --help would reach a parser that does not know help", verb)
		}
	}
}

// usesService: the owner verbs and the cli.run verbs forward their words whole to fleetd.
func usesService(verb string) bool {
	switch verb {
	case "fleet decide", "fleet asks", "fleet away", "fleet back", "fleet whoami", "fleet step", "fleet plan":
		return true
	}
	return !strings.HasPrefix(verb, "fleet chat ") && verb != "fleet dm" && verb != "fleet settings"
}

func TestMovedHelpNeverReachesTheTripwire(t *testing.T) {
	client := buildClient(t)
	table := movedTable()
	routes := table["routes"].(map[string]string)
	for _, verb := range []string{"fleet chat join", "fleet chat ack", "fleet chat search", "fleet decide", "fleet seat list"} {
		routes[verb] = "new"
	}
	_, entry := plantPair(t, client, table)
	for _, args := range [][]string{
		{"chat", "join", "--help"}, {"chat", "ack", "-h"}, {"chat", "search", "--help"}, {"chat", "wait", "--help"},
	} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if code != 0 || stderr != "" || !strings.HasPrefix(out, "usage: fleet chat ") {
			t.Fatalf("%q: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
	// A verb whose service answers help goes to that service, never to the tripwire beside the release (exit 7 here),
	// once the seat has a key to ask it with.
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}
	for _, args := range [][]string{{"decide", "--help"}, {"seat", "list", "--help"}} {
		out, _, code := runEntry(t, t.TempDir(), entry, key, args...)
		if code == 7 || strings.HasPrefix(out, "old ") {
			t.Fatalf("%q reached the tripwire: code=%d out=%q", args, code, out)
		}
	}
	// A not-yet verb's help says so, for either flag: on stdout, exit 0.
	for _, help := range []string{"--help", "-h"} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "chat", "seats", help)
		if !answeredNotYet(out, stderr, code, "fleet chat seats") {
			t.Fatalf("not-yet %s: code=%d out=%q err=%q", help, code, out, stderr)
		}
	}
}

// Seat-list discovery must work in a directory build, before door().
func TestMovedSeatListHelpNeedsNoService(t *testing.T) {
	client := buildClient(t)
	table := movedTable()
	routes := table["routes"].(map[string]string)
	routes["fleet seat list"] = routeNew
	estate, entry := plantPair(t, client, table)
	if err := os.RemoveAll(filepath.Join(estate, "releases", testOld)); err != nil {
		t.Fatal(err)
	}
	for _, selector := range []string{"--help", "-h", "help"} {
		t.Run(selector, func(t *testing.T) {
			out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "seat", "list", selector)
			if code != 0 || stderr != "" || !strings.Contains(out, "--review ROW") || !strings.Contains(out, "UNKNOWN") {
				t.Fatalf("help %q: code=%d out=%q err=%q", selector, code, out, stderr)
			}
		})
	}
	// No shape reaches an older program.
	for _, args := range [][]string{
		{"seat", "list"}, {"seat", "list", "--json"}, {"seat", "list", "--review", "synthetic-row"},
		{"seat", "list", "--all", "--help"}, {"seat", "list", "--", "--help"},
		{"reviewers", "--help"},
	} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if code == 7 || strings.HasPrefix(out, "old ") || strings.Contains(stderr, "old release") {
			t.Errorf("%q: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
	// The table is the answer: a verb it names not yet answers so, its help included, compiled handler or not.
	delete(routes, "fleet seat list")
	table["not_yet"] = map[string]any{"fleet seat list": map[string]string{}}
	doc, err := json.Marshal(table)
	if err != nil {
		t.Fatal(err)
	}
	// The front dispatches by the projection (scripts/routeclient.py); a fixture table is already only what
	// the client decodes, so the same bytes serve as its projection.
	for _, name := range []string{routesFile, routesProjection} {
		if err := os.WriteFile(filepath.Join(filepath.Dir(filepath.Dir(entry)), name), doc, 0o644); err != nil {
			t.Fatal(err)
		}
	}
	for _, selector := range []string{"--help", "-h", "help"} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "seat", "list", selector)
		if selector == "help" {
			continue // a bare word, not a help flag: the not-yet line on stderr, exit 2
		}
		if !answeredNotYet(out, stderr, code, "fleet seat list") {
			t.Errorf("not-yet help %q: code=%d out=%q err=%q", selector, code, out, stderr)
		}
	}
}

func TestDiagnoseNamesTheMovedVerbsUnderIt(t *testing.T) {
	release := t.TempDir()
	table := &routeTable{Routes: map[string]string{"fleet seat": "old", "fleet seat list": "new", "fleet seat where": "new"}}
	next := movedNext(table, release, "fleet", "fleet seat", "fleet seat --help")
	if next != "Moved under it: fleet seat list, fleet seat where (each answers --help)." {
		t.Fatalf("next = %q", next)
	}
	// A moved verb whose handler declined this spelling: the remedy never names the spelling that failed.
	for failed, want := range map[string]string{
		"fleet seat list --bogus": "try fleet seat list --help.",
		"fleet seat list --help":  "try fleet seat list.",
	} {
		if next := movedNext(table, release, "fleet", "fleet seat list", failed); !strings.HasSuffix(next, want) || strings.Contains(next, failed+".") {
			t.Fatalf("after %q the next = %q", failed, next)
		}
	}
	if next := movedNext(&routeTable{Routes: map[string]string{"fleet ready": "old"}}, release, "fleet", "fleet ready", "fleet ready"); next != "fleet --help lists what has moved." {
		t.Fatalf("a leaf's next = %q", next)
	}
}

// fleet/naive-r8 task 10: `fleet store --help` was refused as "has not moved" while every verb under it worked. Help asked of
// such a group lists the served verbs under it; a group with none served keeps its refusal.
func TestGroupHelpListsTheServedVerbsUnderIt(t *testing.T) {
	release := t.TempDir()
	table := &routeTable{Routes: map[string]string{"fleet seat": "old", "fleet seat list": "new", "fleet seat where": "new"}}
	got := groupHelp(table, release, "fleet seat")
	for _, want := range []string{"usage: fleet seat VERB [args]\n", "\n  fleet seat list\n", "\n  fleet seat where\n"} {
		if !strings.Contains(got, want) {
			t.Fatalf("group help = %q, want %q in it", got, want)
		}
	}
	if got := groupHelp(&routeTable{Routes: map[string]string{"fleet ready": "old"}}, release, "fleet ready"); got != "" {
		t.Fatalf("a group with nothing served under it = %q", got)
	}
	if got := helpless([]string{"seat", "--help"}); len(got) != 1 || got[0] != "seat" {
		t.Fatalf("helpless = %q", got)
	}
}

// naive r12: `fleet store --help` still answered "unknown command" — routes.json has no bare "fleet store" row, so
// route() answers "" and the group listing never ran, while every other group's did. The words still name the group.
func TestGroupHelpForAGroupWithNoRouteRow(t *testing.T) {
	release := t.TempDir()
	table := &routeTable{Routes: map[string]string{"fleet store list": "new", "fleet store get": "new", "fleet store backup": "new"}}
	got := groupHelpFor(table, release, "fleet", []string{"store", "--help"}, "")
	for _, want := range []string{"usage: fleet store VERB [args]\n", "\n  fleet store backup\n", "\n  fleet store get\n", "\n  fleet store list\n"} {
		if !strings.Contains(got, want) {
			t.Fatalf("group help = %q, want %q in it", got, want)
		}
	}
	if got := groupHelpFor(table, release, "fleet", []string{"store"}, ""); got != "" {
		t.Fatalf("no help asked = %q", got)
	}
	if got := groupHelpFor(table, release, "fleet", []string{"bogus", "--help"}, ""); got != "" {
		t.Fatalf("an unknown group = %q", got)
	}
	if got := groupHelpFor(table, release, "fleet", []string{"seat", "bogus", "--help"}, "fleet seat"); got != "" {
		t.Fatalf("a routed verb that isn't the asked group = %q", got)
	}
}

func TestTheCatalogSaysHowToAskAndHowToBeDone(t *testing.T) {
	release := t.TempDir()
	table := &routeTable{Routes: map[string]string{"fleet chat dm": "new", "fleet chat meld": "new"}}
	help := productHelp(table, release, "fleet")
	if !strings.Contains(help, "fleet chat dm SEAT '[ACT]") || !strings.Contains(help, "fleet chat meld agree ROOM SHA --author") {
		t.Fatalf("catalog lacks the ask and done moves:\n%s", help)
	}
	if strings.Contains(productHelp(&routeTable{Routes: map[string]string{"fleet chat dm": "old"}}, release, "fleet"), "[ACT]") {
		t.Fatal("the ask move is listed while its verb is not served")
	}
	if !strings.Contains(chatUsage, askHowTo) || !strings.Contains(chatUsage, doneHowTo) {
		t.Fatal("fleet chat --help lacks the ask and done moves")
	}
}

// `fleet --help` named no tasks at all (fleet/naive-r5). One line says where they live, and only while the table routes
// `fleet step`; `fab task --help` names `fleet step` as the way one is created.
func TestTheCatalogSaysWhereTasksLive(t *testing.T) {
	release := t.TempDir()
	help := productHelp(&routeTable{Routes: map[string]string{"fleet step": "old"}}, release, "fleet")
	if !strings.Contains(help, tasksHowTo) || !strings.Contains(help, "fab task handoff ID SEAT (fleet task is the same verb)") {
		t.Fatalf("catalog does not say where tasks live:\n%s", help)
	}
	if strings.Contains(productHelp(&routeTable{Routes: map[string]string{"fleet chat dm": "new"}}, release, "fleet"), "Tasks:") {
		t.Fatal("the tasks line is listed while the table routes no fleet step")
	}
	if strings.Contains(productHelp(&routeTable{Routes: map[string]string{"fab task": "old", "fleet step": "old"}}, release, "fab"), "Tasks:") {
		t.Fatal("the tasks line is fleet's catalog's, not fab's")
	}
}

// Asked-for help is not an error (wt-meldwake-49fdf59: `fleet fleet --help` exited 2 where the old release exits 0).
// Every verb this client answers help for itself exits 0 with its usage on stdout, with an old release beside it and
// with none. The verbs whose service answers help are walked by tests/fleetd/test_naive5.py (EveryHelpExitsZero).
func TestEveryLocalHelpExitsZeroWithAndWithoutAnOldRelease(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	routes := map[string]string{}
	for verb := range routeHandlers {
		routes[verb] = "new"
	}
	table["routes"] = routes
	estate, entry := plantPair(t, client, table)
	var local []string
	for verb := range routeHandlers {
		if strings.HasPrefix(verb, "fleet ") && strings.HasPrefix(localUsage(verb), "usage: ") {
			local = append(local, verb)
		}
	}
	slices.Sort(local)
	if len(local) < 10 {
		t.Fatalf("only %d client-answered verbs: localUsage did not load", len(local))
	}
	for _, old := range []bool{true, false} {
		if !old {
			if err := os.RemoveAll(filepath.Join(estate, "releases", testOld)); err != nil {
				t.Fatal(err)
			}
		}
		for _, verb := range local {
			for _, help := range []string{"--help", "-h"} {
				args := append(strings.Fields(verb)[1:], help)
				home := t.TempDir()
				out, stderr, code := runEntry(t, home, entry, helpHomeEnv(home), args...)
				helpLeftHomeAsItWas(t, home, args)
				if code != 0 || !strings.HasPrefix(out, "usage: ") || strings.HasPrefix(out, "old ") {
					t.Errorf("old release present=%v: fleet %s: code=%d out=%q err=%q", old, strings.Join(args, " "), code, out, stderr)
				}
			}
		}
	}
}

// naive round 5: `fleet asks --help` exited 2. The walk covers the whole help tree, every verb routes.json names, moved
// or not, in the try copy's shape: no old program, its stand-in is `fleetc routes diagnose`, and no fleetd key, so a
// verb fleetd serves falls back to that stand-in as well. Each help ask exits 0; a non-help call that fell back still
// exits 3.
func TestEveryHelpInTheTreeExitsZeroWithoutAnOldRelease(t *testing.T) {
	client := buildClient(t)
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var table map[string]any
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	// The shipped routes and domains, plus a synthetic not_yet row to exercise the not-yet help & refusal path.
	table["services"] = testTable("new")["services"]
	table["not_yet"] = map[string]any{"fleet health": map[string]any{"owner": "test"}}
	estate, entry := plantPair(t, client, table)
	// fleet pr is fabc's: a release carries fabc-client beside fleetc.
	fabc := exec.Command("go", "build", "-o", filepath.Join(estate, "releases", testNew, "bin", "fabc-client"), "../fabc")
	if out, err := fabc.CombinedOutput(); err != nil {
		t.Fatalf("go build fabc: %v\n%s", err, out)
	}
	// A release script answers its own help (tests/test_lander.py runs the real one); here, where no python is on PATH, a
	// stand-in proves the front reaches it with no key and no old release.
	scripts, _ := table["scripts"].(map[string]any)
	for _, file := range scripts {
		script := filepath.Join(estate, "releases", testNew, file.(string))
		if err := os.MkdirAll(filepath.Dir(script), 0o755); err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(script, []byte("#!/bin/sh\necho \"usage: $1\"\n"), 0o755); err != nil {
			t.Fatal(err)
		}
	}
	walked := 0
	spellings := []string{}
	for verb := range table["routes"].(map[string]any) {
		spellings = append(spellings, verb)
	}
	for spelling := range table["not_yet"].(map[string]any) {
		if !strings.Contains(spelling, " -") {
			spellings = append(spellings, spelling)
		}
	}
	for _, verb := range spellings {
		words := strings.Fields(verb)
		if words[0] != "fleet" {
			continue // fab's verbs answer from fabc and fabd, walked in cmd/fabc
		}
		for _, help := range []string{"--help", "-h"} {
			args := append(slices.Clone(words[1:]), help)
			home := t.TempDir()
			out, stderr, code := runEntry(t, home, entry, helpHomeEnv(home), args...)
			helpLeftHomeAsItWas(t, home, args)
			if code != 0 || out == "" {
				t.Errorf("fleet %s: code=%d out=%q err=%q", strings.Join(args, " "), code, out, stderr)
			}
			walked++
		}
	}
	if walked < 100 {
		t.Fatalf("walked %d help asks: routes.json did not load", walked)
	}
	if out, stderr, code := runEntry(t, t.TempDir(), entry, nil, "health"); !answeredNotYet(out, stderr, code, "fleet health") {
		t.Fatalf("a bare not-yet verb: code=%d out=%q err=%q", code, out, stderr)
	}
}

// helpHomeEnv points HOME and FAB_HOME at the ask's own home too (runEntry sets FLEET_HOME to it): a help ask writes nowhere
// a person's state lives (naive test 11-06: `repo-backup --help` ran a backup; tests/test_help_is_inert.py).
func helpHomeEnv(home string) []string {
	return []string{"HOME=" + home, "FAB_HOME=" + filepath.Join(home, ".fab")}
}

// helpLeftHomeAsItWas fails the ask that created anything under its empty home.
func helpLeftHomeAsItWas(t *testing.T, home string, args []string) {
	t.Helper()
	left, err := os.ReadDir(home)
	if err != nil {
		t.Fatal(err)
	}
	if len(left) > 0 {
		t.Errorf("fleet %s wrote into the home: %v", strings.Join(args, " "), left)
	}
}
