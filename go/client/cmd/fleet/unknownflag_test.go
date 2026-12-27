package main


import (
	"strings"
	"testing"
)

const madeUp = "--zz-made-up"

const oneDash = "-z"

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
		for _, flag := range []string{madeUp, oneDash} {
			args := append(append([]string{}, c.words...), flag)
			out, stderr, code := runEntry(t, t.TempDir(), entry, key, args...)
			if c.old && !answeredNotYet(out, stderr, code, c.verb+" "+flag) {
				t.Errorf("%q: want not-yet naming %s, got code=%d out=%q err=%q", args, flag, code, out, stderr)
				continue
			}
			if code != 2 || !strings.Contains(stderr, strings.TrimLeft(flag, "-")) {
				t.Errorf("%q: want exit 2 naming %s, got code=%d out=%q err=%q", args, flag, code, out, stderr)
			}
		}
	}
	if line := chatUnknownFlagLine("fleet chat wait", "--followw", transportFlags().with(chatFlags{"follow": false, "once": false})); !strings.Contains(line, "unknown flag --followw") || !strings.Contains(line, "the nearest is --follow") {
		t.Errorf("the refusal named no nearest flag: %q", line)
	}
}
