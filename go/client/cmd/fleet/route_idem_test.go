package main

// Litany #29: the front's transport-drop retry asks routes.json whether a
// verb is idempotent, and the resident asks fleetd/seats/ops.py `writes`.
// The two tables disagreed: `fleet seat mood kudos` (a write) routed under
// the `fleet seat mood` read, so a dropped connection was retried and the
// sticker could be given twice; and `fleet accounts store --retire --apply`,
// `fleet accounts short add|alias|bind` and `fleet seat face` wrote while
// the resident classified them reads. These pin the front's half against the
// shipped table: the spellings below must classify the way ops.writes does
// (tests/fleetd/test_ops_writes.py holds the resident's half).

import (
	"os"
	"path/filepath"
	"testing"
)

// idempotentSpelling is the classification a call gets: the route the argv
// resolves to, its domain, and idempotent's answer — exactly what the
// transport-drop arm of serve() asks.
func idempotentSpelling(t *testing.T, table *routeTable, args ...string) bool {
	t.Helper()
	verb, route := table.route("fleet", args)
	if route != routeNew {
		t.Fatalf("fleet %v routes %q, want new", args, route)
	}
	_, domain := table.domainOf("fleet", args)
	return idempotent(verb, domain)
}

func TestTransportDropRetryFollowsTheWritesTable(t *testing.T) {
	cwd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	table, err := readRoutes(filepath.Clean(filepath.Join(cwd, "../../..")))
	if err != nil {
		t.Fatalf("routes.json did not load: %v", err)
	}
	for _, tc := range []struct {
		args []string
		want bool
		why  string
	}{
		// Reads: repeating them applies nothing twice, so a drop may be retried.
		{[]string{"seat", "list"}, true, "a read"},
		{[]string{"seat", "mood"}, true, "the mood rollup reads"},
		{[]string{"seat", "mood", "some-seat"}, true, "one seat's mood reads"},
		{[]string{"seat", "mood", "rank"}, true, "rank reads the causes check-ins named"},
		// Writes: never retried; the message says the outcome is unknown.
		{[]string{"accounts", "names"}, false, "names lists in both reads and written_by: the table keeps it off the retry path"},
		{[]string{"seat", "mood", "set"}, false, "set records a check-in"},
		{[]string{"seat", "mood", "kudos", "seat-a", "nice"}, false, "kudos gives a sticker once"},
		{[]string{"seat", "face", "(^_^)"}, false, "face claims a glyph once"},
		{[]string{"accounts", "store", "--retire", "--apply"}, false, "--retire --apply renames files"},
		{[]string{"accounts", "short", "add", "a@b.c"}, false, "add writes the shortname table"},
		{[]string{"accounts", "short", "alias", "s", "l"}, false, "alias writes the shortname table"},
		{[]string{"accounts", "short", "bind", "seat-a", "s"}, false, "bind writes the shortname table"},
	} {
		if got := idempotentSpelling(t, table, tc.args...); got != tc.want {
			t.Errorf("fleet %v: idempotent=%v, want %v (%s)", tc.args, got, tc.want, tc.why)
		}
	}
}
