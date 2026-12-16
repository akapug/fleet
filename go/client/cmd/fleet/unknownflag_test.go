package main

// A served verb never ignores a flag it does not know (`fleet chat meld standing PEER --say TEXT` exited 0 and dropped the text).
// The verbs whose words fleetd parses are walked in tests/fleetd/test_unknown_flag_refused.py; these are the ones this client
// parses itself (its CLIENT_PARSED, less fabc's). Each, given a made-up flag, refuses with exit 2 naming the flag before it
// reaches any service, or, for a spelling this tree has not taken, answers that spelling not in fleet 0.1 yet, naming the flag.

import (
	"strings"
	"testing"
)

const madeUp = "--zz-made-up"

func TestEveryClientParsedVerbRefusesAMadeUpFlag(t *testing.T) {
	client := buildClient(t)
	table := movedTable()
	routes := table["routes"].(map[string]string)
	cases := []struct {
		verb  string
		words []string
		old   bool // the handler declines the spelling: it answers not-yet by its verb and flags
	}{
		{"fleet chat join", []string{"chat", "join"}, false},
		{"fleet chat pending", []string{"chat", "pending"}, false},
		{"fleet chat rooms", []string{"chat", "rooms"}, false},
		{"fleet chat wait", []string{"chat", "wait"}, false},
		{"fleet chat read", []string{"chat", "read", "--room", "r"}, false},
		{"fleet chat seat rename", []string{"chat", "seat", "rename", "a"}, false},
		{"fleet chat seat rename", []string{"chat", "seat", "rename"}, false},
		{"fleet chat seat disown", []string{"chat", "seat", "disown", "a"}, false},
		{"fleet chat search", []string{"chat", "search", "x"}, true},
		{"fleet identity grant", []string{"identity", "grant"}, false},
		{"fleet identity grant", append([]string{"identity", "grant"}, grantArgs()...), false},
		{"fleet identity reconcile", []string{"identity", "reconcile"}, false},
		{"fleet identity reconcile", []string{"identity", "reconcile", "--name", "legacy", "--public-key", strings.Repeat("a", 64), "--role", "integrator", "--key", "upgrade"}, false},
		{"fleet chat verify", []string{"chat", "verify"}, false},
		{"fleet chat verify", []string{"chat", "verify", "--room", "r"}, false},
		{"fleet chat transport", []string{"chat", "transport"}, false},
		{"fleet chat transport", []string{"chat", "transport", "status"}, false},
		{"fleet help", []string{"help"}, false},
		{"fleet help", []string{"help", "chat"}, false},
	}
	for _, c := range cases {
		routes[c.verb] = routeNew
	}
	_, entry := plantPair(t, client, table)
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}
	for _, c := range cases {
		args := append(append([]string{}, c.words...), madeUp)
		out, stderr, code := runEntry(t, t.TempDir(), entry, key, args...)
		if c.old && !answeredNotYet(out, stderr, code, c.verb+" "+madeUp) {
			t.Errorf("%q: want not-yet naming %s, got code=%d out=%q err=%q", args, madeUp, code, out, stderr)
			continue
		}
		if code != 2 || !strings.Contains(stderr, strings.TrimLeft(madeUp, "-")) {
			t.Errorf("%q: want exit 2 naming %s, got code=%d out=%q err=%q", args, madeUp, code, out, stderr)
		}
	}
}
