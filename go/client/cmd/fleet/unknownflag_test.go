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

func TestAFlagFarFromEveryOtherIsNotGivenANearestOne(t *testing.T) {
	read := transportFlags().with(chatFlags{"after": true, "dm": false, "full": false, "id": true, "last": true, "limit": true,
		"room": true, "seat": true, "seq": true, "short": false, "since": true})
	for word, way := range map[string]string{
		"--unread":    "fleet chat read --dm",
		"--from":      "fleet chat search",
		"--from=anna": "fleet chat search",
	} {
		line := chatUnknownFlagLine("fleet chat read", word, read)
		if strings.Contains(line, "nearest") || !strings.Contains(line, "unknown flag "+word) || !strings.Contains(line, "`"+way) ||
			!strings.Contains(line, "it takes --after VALUE") {
			t.Errorf("%s: want `%s and no nearest flag in %q", word, way, line)
		}
	}
	// The same word at another verb has no such way, and still no false one.
	if line := chatUnknownFlagLine("fleet chat rooms", "--unread", transportFlags().with(chatFlags{"show-last": false, "seat": true})); strings.Contains(line, "nearest") || strings.Contains(line, "--dm") {
		t.Errorf("rooms --unread: %q", line)
	}
	for word, near := range map[string]string{"--limt": "--limit", "--rooms": "--room", "-sinc": "--since", "--sea": "--seat"} {
		if line := chatUnknownFlagLine("fleet chat read", word, read); !strings.Contains(line, "the nearest is "+near+";") {
			t.Errorf("%s: want the nearest %s in %q", word, near, line)
		}
	}
}
