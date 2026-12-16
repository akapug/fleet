package main

import (
	"strings"
	"testing"
)

// `fleet chat verify` and `fleet chat transport status` are fleetd's (fleetd/chatread/signing.py). `transport ack` has no 0.1
// handler yet, so its exact spelling alone answers not-yet, and the read never captures it.
func TestSigningReadsAreServedHereAndOnlyTransportAckIsNotYet(t *testing.T) {
	client := buildClient(t)
	table := movedTable()
	routes := table["routes"].(map[string]string)
	routes["fleet chat verify"], routes["fleet chat transport"] = "new", "new"
	table["not_yet"] = map[string]any{"fleet chat seats": map[string]string{}, "fleet chat transport ack": map[string]string{}}
	_, entry := plantPair(t, client, table)
	for _, args := range [][]string{{"chat", "transport", "ack", "--all"}, {"chat", "transport", "ack", "--profile", "p"}} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if !answeredNotYet(out, stderr, code, "fleet chat transport ack") {
			t.Errorf("%v: code %d out %q stderr %q", args, code, out, stderr)
		}
	}
	// Served here: with no seat key the call reaches no service and says so.
	for _, args := range [][]string{{"chat", "transport"}, {"chat", "transport", "status"}, {"chat", "verify"},
		{"chat", "verify", "--room", "r"}, {"chat", "verify", "--room=r"}} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, args...)
		if code != 2 || strings.Contains(out, "old ") || !strings.Contains(stderr, "no seat key") {
			t.Errorf("%v: code %d out %q stderr %q", args, code, out, stderr)
		}
	}
	// A spelling the handler declines answers not-yet by its verb and flags.
	for _, tc := range []struct {
		args     []string
		spelling string
	}{{[]string{"chat", "transport", "bogus"}, "fleet chat transport"}, {[]string{"chat", "verify", "--room"}, "fleet chat verify --room"},
		{[]string{"chat", "verify", "x"}, "fleet chat verify"}} {
		out, stderr, code := runEntry(t, t.TempDir(), entry, nil, tc.args...)
		if !answeredNotYet(out, stderr, code, tc.spelling) {
			t.Errorf("%v: code %d out %q stderr %q", tc.args, code, out, stderr)
		}
	}
}

func TestSigningHandlersDeclineWhatTheyDoNotServe(t *testing.T) {
	call := routeCall{socket: "/nonexistent/fleetd.sock"}
	for _, args := range [][]string{{"ack", "--all"}, {"status", "extra"}, {"--room", "r"}} {
		if got := serveChatTransport(args, call); got.served || got.miss != nil {
			t.Errorf("transport %v: %#v", args, got)
		}
	}
	for _, args := range [][]string{{"--room"}, {"--room", "a", "--room", "b"}, {"--room="}, {"--seat", "s"}, {"room"}} {
		if got := serveChatVerify(args, call); got.served || got.miss != nil {
			t.Errorf("verify %v: %#v", args, got)
		}
	}
}
