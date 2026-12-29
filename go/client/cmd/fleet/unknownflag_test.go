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
	}{
		{"fleet chat join", []string{"chat", "join"}},
		{"fleet chat pending", []string{"chat", "pending"}},
		{"fleet chat rooms", []string{"chat", "rooms"}},
		{"fleet chat wait", []string{"chat", "wait"}},
		{"fleet chat read", []string{"chat", "read", "--room", "r"}},
		{"fleet chat seat rename", []string{"chat", "seat", "rename", "a"}},
		{"fleet chat seat rename", []string{"chat", "seat", "rename"}},
		{"fleet chat seat disown", []string{"chat", "seat", "disown", "a"}},
		{"fleet chat search", []string{"chat", "search", "x"}},
		{"fleet identity grant", []string{"identity", "grant"}},
		{"fleet identity grant", append([]string{"identity", "grant"}, grantArgs()...)},
		{"fleet identity reconcile", []string{"identity", "reconcile"}},
		{"fleet identity reconcile", []string{"identity", "reconcile", "--name", "legacy", "--public-key", strings.Repeat("a", 64), "--role", "integrator", "--key", "upgrade"}},
		{"fleet chat verify", []string{"chat", "verify"}},
		{"fleet chat verify", []string{"chat", "verify", "--room", "r"}},
		{"fleet chat transport", []string{"chat", "transport"}},
		{"fleet chat transport", []string{"chat", "transport", "status"}},
		{"fleet help", []string{"help"}},
		{"fleet help", []string{"help", "chat"}},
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
			if code != 2 || strings.Contains(stderr, "not in fleet 0.1") || !strings.Contains(stderr, strings.TrimLeft(flag, "-")) {
				t.Errorf("%q: want exit 2 naming %s, got code=%d out=%q err=%q", args, flag, code, out, stderr)
			}
		}
	}
	if line := chatUnknownFlagLine("fleet chat wait", "--followw", transportFlags().with(chatFlags{"follow": false, "once": false})); !strings.Contains(line, "unknown flag --followw") || !strings.Contains(line, "the nearest is --follow") {
		t.Errorf("the refusal named no nearest flag: %q", line)
	}
}

func TestABodyFlagBeforeTheChatVerbIsToldToFollowIt(t *testing.T) {
	out, stderr, code := runCLI(t, "", "chat", "--stdin", "post")
	if code != 2 || !strings.Contains(stderr, "goes after the verb") {
		t.Fatalf("code=%d out=%q err=%q", code, out, stderr)
	}
}
