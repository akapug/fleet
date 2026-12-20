package main

import (
	"strings"
	"testing"
)

func TestChatReadHelpSeparatesRoomNumbersFromWakeAndContinuation(t *testing.T) {
	table := movedTable()
	table["routes"].(map[string]string)["fleet help"] = routeNew
	_, entry := plantPair(t, buildClient(t), table)
	for _, args := range [][]string{{"chat", "read", "--help"}, {"help", "chat", "read"}} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if code != 0 || stderr != "" {
			t.Fatalf("%v: exit %d: %s", args, code, stderr)
		}
		for _, want := range []string{"[n]", "skips reactions", "--since N", "zero-based", "--after ID", "exact row ID", "fleet chat wait", "wake cursor", "not the read cursor"} {
			if !strings.Contains(out, want) {
				t.Fatalf("%v missing %q: %s", args, want, out)
			}
		}
	}
	const anchor = "abc123456789"
	fields, _, _, _, _, why := parseChatReadArgs([]string{"--room", "example", "--after", anchor})
	if why != "" || fields["room"] != "example" || fields["after"] != anchor || fields["since"] != nil {
		t.Fatalf("exact room continuation: room=%v after=%v since=%v error=%s", fields["room"], fields["after"], fields["since"], why)
	}
}
