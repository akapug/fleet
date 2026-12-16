package main

// The two guards on `fab work`'s pages live here, in the test binary the gate actually runs (tests/test_fab_infra.py
// runs ./cmd/fabc and ./cmd/fleet and no other Go package), beside the readUsage("work") copy they were written
// against. A comparison nobody runs is not a guard: the table itself is client/internal/workverbs, and these read it
// through its exported surface.

// THE TWO PAGES MUST NAME THE SAME FLAGS, because a caller reads one of them. They were two literals and they had
// drifted: the usage line named `--generation` on release and `--force --reason TEXT` on stash (fabd/workverb.py
// accepts both) while the index page did not, and the index page hid `--json`, `--all` and `--repo PATH` behind the
// word `[selectors]`. A caller who scans the index for how to do something is told by it that the flag does not exist.
//
// This guard reads the RENDERED pages, not the table, so it holds whichever shape the table takes: for every verb
// fleetd serves, the flags its index row names and the flags its clause on the usage line names are one set. The
// installer's row is pinned below against the parser that accepts its flags, since fleetd does not serve that verb
// and the usage line never carries it.

import (
	"os"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/workverbs"
)

var flagToken = regexp.MustCompile(`--[a-z][a-z-]*`)

// indexRowText answers a verb's index row as the rendered page prints it: the line after the header that names the
// verb, with no gloss continuation line (those are indented to workverbs.GlossColumn and carry no grammar).
func indexRowText(page, name string) string {
	for _, line := range strings.Split(page, "\n") {
		if !strings.HasPrefix(line, "  ") || strings.HasPrefix(line, strings.Repeat(" ", workverbs.GlossColumn)) {
			continue
		}
		row := strings.TrimPrefix(line, "  ")
		if fields := strings.Fields(row); len(fields) > 0 && fields[0] == name {
			return row
		}
	}
	return ""
}

// usageClauses answers a verb's clauses on the rendered usage line: the line before the prose, split on " | ", each
// piece being one spelling of one verb. A verb spelled twice (`release ... | release LANE --stale`) answers both.
func usageClauses(page, name string) []string {
	line, _, _ := strings.Cut(page, "\n")
	line = strings.TrimPrefix(line, "usage: fab work ")
	var out []string
	for _, clause := range strings.Split(line, " | ") {
		if fields := strings.Fields(clause); len(fields) > 0 && fields[0] == name {
			out = append(out, clause)
		}
	}
	return out
}

func flagsIn(text string) map[string]bool {
	out := map[string]bool{}
	for _, flag := range flagToken.FindAllString(text, -1) {
		out[flag] = true
	}
	return out
}

func sameFlags(a, b map[string]bool) bool {
	if len(a) != len(b) {
		return false
	}
	for flag := range a {
		if !b[flag] {
			return false
		}
	}
	return true
}

func names(f map[string]bool) []string {
	var out []string
	for flag := range f {
		out = append(out, flag)
	}
	return out
}

// TestBothPagesNameTheSameFlags is the guard on the drift class itself.
func TestBothPagesNameTheSameFlags(t *testing.T) {
	served := 0
	for _, v := range workverbs.Rows() {
		if !v.Served {
			continue
		}
		index := flagsIn(indexRowText(workverbs.BarePage(), v.Name))
		if indexRowText(workverbs.BarePage(), v.Name) == "" {
			t.Fatalf("the index page has no row for %s: this guard would compare nothing", v.Name)
		}
		clauses := usageClauses(workverbs.HelpPage(), v.Name)
		if len(clauses) == 0 {
			t.Fatalf("the usage line has no clause for the served verb %s", v.Name)
		}
		called := flagsIn(strings.Join(clauses, " "))
		if !sameFlags(index, called) {
			t.Errorf("%s: the index page names %v; the usage line names %v", v.Name, names(index), names(called))
		}
		served++
	}
	if served < 5 {
		t.Fatalf("compared %d served verbs: the reader saw almost nothing", served)
	}
}

// TestTheGuardBitesOnTheDriftItCured is the control. Each line below is a page row exactly as the pre-cure tree
// printed it beside the usage clause it contradicted; the comparison above must refuse every one of them, or the
// guard is inert.
func TestTheGuardBitesOnTheDriftItCured(t *testing.T) {
	cured := []struct{ index, usage, why string }{
		{"  release [<lane>] --lease ID [--park] [--superseded REASON] | release <lane> --stale",
			"release [LANE] --lease ID [--park] [--superseded REASON] [--generation N|none]",
			"--generation was accepted by fabd/workverb.py and named on one page only"},
		{"  stash push <msg> | stash list|apply|pop|drop|show <msg> [--lane]",
			"stash push MSG [--lane] [--force --reason TEXT]",
			"--force --reason was accepted by fabd/workverb.py and named on one page only"},
		{"  list [selectors]",
			"list [--json] [--all] [--repo PATH]",
			"the index hid three flags behind the word selectors"},
	}
	for _, c := range cured {
		if sameFlags(flagsIn(c.index), flagsIn(c.usage)) {
			t.Errorf("the guard passes the drift it was written to cure: %s (%q vs %q)", c.why, c.index, c.usage)
		}
	}
}

// The install-guard row told a caller `[--apply]` while the installer it routes to (scripts/install_commithooks.py,
// routes.json's `scripts` row) also takes --profile and --registered, the profile being what decides whether the hooks
// are the leak guard or the rail's. A caller who read the index for how to arm a rail repository was told there was no
// such flag. This guard reads the installer's own parser and refuses a row that leaves one of its flags out, and
// refuses a row that names a flag the parser does not take, so the page cannot go stale again without a red test: the
// page and the parser are the two halves of one contract, and this is the only place they are compared.

// installerFlags answers the long flags the native entry's parser takes, minus the ones the page does not repeat:
// --repo is on the page's own `usage:` header for every verb, and a flag argparse suppresses is not one a caller is
// meant to read.
func installerFlags(t *testing.T) []string {
	t.Helper()
	raw, err := os.ReadFile(filepath.Join("..", "..", "..", "scripts", "install_commithooks.py"))
	if err != nil {
		t.Fatalf("read the installer whose flags this page prints: %v", err)
	}
	source := string(raw)
	at := strings.Index(source, `description="Install native leak guard hooks and release-owned scanners"`)
	if at < 0 {
		t.Fatal("the native entry's parser was not found: the installer moved and this guard is reading nothing")
	}
	body := source[at:]
	if end := strings.Index(body, "\n    words = "); end > 0 {
		body = body[:end]
	}
	seen := map[string]bool{}
	var flags []string
	for _, call := range regexp.MustCompile(`(?m)^\s*parser\.add_argument\("(--[a-z-]+)"([^\n]*)$`).FindAllStringSubmatch(body, -1) {
		if strings.Contains(call[2], "argparse.SUPPRESS") || call[1] == "--repo" {
			continue
		}
		if !seen[call[1]] {
			seen[call[1]] = true
			flags = append(flags, call[1])
		}
	}
	if len(flags) < 3 {
		t.Fatalf("read %d flags from the installer: the parser moved and the guard would pass by seeing nothing", len(flags))
	}
	slices.Sort(flags)
	return flags
}

// rowFlags is a row's flags as bare names, whatever brackets the page prints around them.
func rowFlags(row workverbs.Verb) []string {
	var out []string
	for _, flag := range row.Flags {
		out = append(out, flagToken.FindString(flag))
	}
	slices.Sort(out)
	return out
}

// TestTheInstallGuardRowNamesTheInstallerFlags is the guard on the one row whose contract is a parser in another
// language. It is an equality, both ways: a flag the parser gains and the page omits is the staleness this
// cured, and a flag the page names and the parser refuses is a page that teaches a refusal.
func TestTheInstallGuardRowNamesTheInstallerFlags(t *testing.T) {
	want := installerFlags(t)
	var row workverbs.Verb
	for _, v := range workverbs.Rows() {
		if v.Name == "install-guard" {
			row = v
		}
	}
	if row.Name == "" {
		t.Fatal("the index page has no install-guard row at all")
	}
	if got := rowFlags(row); !slices.Equal(got, want) {
		t.Fatalf("the index row prints %v; scripts/install_commithooks.py takes %v (--repo is the page header's)", got, want)
	}
}

// TestTheGuardBitesOnTheRowItCured is the control: the row as the pre-cure tree printed it was `[--apply]` alone, so
// the equality above must refuse exactly that row. Without this, a comparison that had gone inert would pass any row.
func TestTheGuardBitesOnTheRowItCured(t *testing.T) {
	preCure := []string{"--apply"}
	if slices.Equal(preCure, installerFlags(t)) {
		t.Fatalf("the installer now reads as %v, the row this guard was written against: nothing left to tell apart",
			installerFlags(t))
	}
}
