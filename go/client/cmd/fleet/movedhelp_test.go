package main

import (
	"encoding/json"
	"github.com/akapug/fleet/client/internal/testdir"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The class this guards: a verb whose domain has moved into this release must not
// hand its help to the old release when there is no seat key. The old release's
// usage describes a verb this tree no longer implements, so printing it teaches a
// caller a spelling that now refuses. This was pinned as a residual by three fold
// lanes (prune, searchfold, transcript) because the front fell back unconditionally.
//
// The check is TABLE-DRIVEN over routeHandlers (every verb this release serves), so
// a verb moved later is covered without anyone remembering to add it here. A test
// that listed the five known verbs by hand would go stale on the sixth.
func TestMovedVerbsKeepHelpOffTheOldRelease(t *testing.T) {
	// The expected set is built WITHOUT calling movedHelp: the predicate under test
	// must never select its own test cases, or a predicate that wrongly returned
	// false for one verb would simply drop that verb from the walk and still pass.
	// The exemption is by identity, named explicitly, so it cannot drift.
	exempt := "fleet pr"
	expected := 0
	for verb := range routeHandlers {
		if verb == exempt {
			continue
		}
		expected++
		if !movedHelp(verb, routeDomain{Writer: writerNew}) {
			t.Errorf("%s has a handler in this tree, so its keyless help says where its usage is", verb)
		}
	}
	if expected == 0 {
		t.Fatal("routeHandlers is empty: this test would pass over nothing")
	}
	// The exemption itself is asserted, so it stays a decision rather than a hole.
	if movedHelp(exempt, routeDomain{Writer: writerNew}) {
		t.Errorf("%s is exempt: fabc answers its help", exempt)
	}
}

// The exemption and a spelling with no handler: neither claims a local answer.
func TestExemptAndUnhandledVerbsClaimNoLocalHelp(t *testing.T) {
	if movedHelp("fleet pr", routeDomain{Writer: writerNew}) {
		t.Error("fleet pr is exempt: fabc answers its help")
	}
	if movedHelp("fleet not-a-real-verb", routeDomain{Writer: writerNew}) {
		t.Error("a spelling with no handler here must fall through, not claim a local refusal")
	}
}

// ranOld reports the planted old half's own marker: a line that STARTS with "old ".
// A plain substring match would also hit this front's own prose about "the old
// release", which made the first version of this arm report every verb as a leak.
func ranOld(out string) bool {
	for _, line := range strings.Split(out, "\n") {
		if strings.HasPrefix(line, "old ") {
			return true
		}
	}
	return false
}

// TestMovedVerbsKeylessHelpNeverExecsTheOldRelease is the REAL-FRONT arm: it drives the compiled entry point against a
// planted release with a tripwire sibling that prints "old <args>" and exits 7 (plantPair). Nothing names the sibling, so
// a verb's keyless `--help` that reached it would print that marker. The walk is TABLE-DRIVEN over the shipped routes,
// so a verb moved later is covered without anyone remembering to add it here.
//
// The control is the negative half: the tripwire run directly MUST print the marker, proving the arm can see it.
func TestMovedVerbsKeylessHelpNeverExecsTheOldRelease(t *testing.T) {
	client := buildClient(t)
	raw, err := os.ReadFile(filepath.Join(testdir.Dir(t), routesFile))
	if err != nil {
		t.Fatal(err)
	}
	var table map[string]any
	if err := json.Unmarshal(raw, &table); err != nil {
		t.Fatal(err)
	}
	shipped := shippedTable(t)
	estate, entry := plantPair(t, client, table)
	tripwire := filepath.Join(estate, "releases", testOld, "bin", "fleet")
	if out, _, code := runEntry(t, t.TempDir(), tripwire, nil, "chat", "read", "--help"); !ranOld(out) || code != 7 {
		t.Fatalf("control: the tripwire did not print its marker (out %q): this arm proves nothing", out)
	}
	checked := 0
	for verb, route := range shipped.Routes {
		if route != routeNew || !strings.HasPrefix(verb, "fleet ") || verb == "fleet pr" {
			continue
		}
		if _, script := shipped.Scripts[verb]; script {
			continue // a release script answers its own help
		}
		words := strings.Fields(verb)[1:]
		checked++
		home := t.TempDir()
		out, stderr, code := runEntry(t, home, entry,
			[]string{"FLEETD_SOCK=" + filepath.Join(home, "absent.sock")}, append(words, "--help")...)
		if ranOld(out) || code == 7 {
			t.Errorf("%s --help reached the tripwire: code %d out %q stderr %q", verb, code, out, stderr)
		}
	}
	if checked < 50 {
		t.Fatalf("checked %d moved verbs: the routes map did not load, so this walk proves nothing", checked)
	}
}
