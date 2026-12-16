package main

import (
	"strings"
	"testing"
)

// #7's compat aliases register `fleet q` children `routes` does not carry (`fleet q goal`
// rides `fleet q compat`): an unregistered child is an unknown command, exit 3, on
// both spellings — where the q group used to answer "registered", exit 0 on --help.
func TestQGroupUnknownChildrenAreDiagnosedUnknown(t *testing.T) {
	client := buildClient(t)
	table := testTable("new")
	table["routes"] = map[string]string{"fleet q": "new"}
	table["aliases"] = map[string][]string{
		"fleet q goal": {"fleet", "q", "compat", "fleet", "q", "goal"},
	}
	table["domains"] = map[string]any{"bones_q": map[string]any{"prefix": "fleet q", "writer": "new"}}
	_, entry := plantPair(t, client, table)
	for _, args := range [][]string{
		{"routes", "diagnose", "fleet", "q", "zzzz-unknown"},
		{"routes", "diagnose", "fleet", "q", "zzzz-unknown", "--help"},
		{"routes", "diagnose", "fleet", "q", "compat", "zzzz-unknown"},
	} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if code != 3 || out != "" || !strings.Contains(stderr, "unknown command") || !strings.Contains(stderr, "Nothing changed") {
			t.Errorf("%v: code=%d out=%q err=%q", args, code, out, stderr)
		}
	}
	// A child that completes a registered alias spelling keeps its own diagnostic.
	_, stderr, code := runEntry(t, t.TempDir(), entry, nil, "routes", "diagnose", "fleet", "q", "goal")
	if code != 3 || !strings.Contains(stderr, "registered") {
		t.Errorf("registered alias child: code=%d err=%q", code, stderr)
	}
}
