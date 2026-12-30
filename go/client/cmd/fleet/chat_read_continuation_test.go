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

// `fleet chat read --room R --help` was "unknown flag --help; the nearest is --full", and `fleet chat dm SEAT --read --help`
// read the room. A help ask at the end of a call that carries no free text prints that verb's page, asks nobody and marks
// nothing read.
func TestAHelpAskBehindOtherWordsOfAChatReadIsHelp(t *testing.T) {
	table := shippedTable(t)
	_, entry := plantPair(t, buildClient(t), map[string]any{"routes": table.Routes, "domains": table.Domains, "services": table.Services, "not_yet": table.NotYet, "retired": table.Retired})
	// With a key, as every agent has one: without it the front prints a page for any call that holds the word.
	key := []string{"FLEETD_KEY_FILE=" + writeSeatKey(t)}
	for typed, page := range map[string]string{
		"read --room r --last 1 --help": "usage: fleet chat read",
		"read --id abc12345 -h":         "usage: fleet chat read",
		"read --dm --help":              "usage: fleet chat read",
		"dm seat-b --read --help":       "usage: fleet chat dm",
		"pending --outbound --help":     "usage: fleet chat pending",
		"wait --seat s --help":          "usage: fleet chat wait",
		"ack abc12345 done --help":      "usage: fleet chat ack",
		"react abc12345 x --help":       "usage: fleet chat react",
		"redact abc12345 --help":        "usage: fleet chat redact",
		"join --room r --help":          "usage: fleet chat join",
		"rooms --show-last --help":      "usage: fleet chat rooms",
	} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, key, append([]string{"chat"}, strings.Fields(typed)...)...)
		if code != 0 || !strings.Contains(out, page) || stderr != "" {
			t.Errorf("fleet chat %s: want its page and exit 0, got %d %.160q %.200q", typed, code, out, stderr)
		}
	}
	// Words of a text stay text: these are sent or refused as before, and are never taken for a help ask.
	for _, typed := range []string{"post --room r try it with --help", "dm seat-b try it with --help", "ack abc12345 done --note see --help", "read --room r -- --help"} {
		out, _, _ := runEntry(t, t.TempDir(), entry, key, append([]string{"chat"}, strings.Fields(typed)...)...)
		if strings.Contains(out, "usage: fleet chat") {
			t.Errorf("fleet chat %s: a word of the text was taken for a help ask: %.160q", typed, out)
		}
	}
}
