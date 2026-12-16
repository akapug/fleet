package main

import "testing"

// A pane host starts a native seat as `fleet launch --seat S -- ...` with no key in its environment: the seat's own key file is
// read only for a --seat word before `--` that is a seat name.
func TestLaunchSeatReadsOnlyTheSeatWordBeforeTheDoubleDash(t *testing.T) {
	cases := map[string][]string{
		"example-seat": {"--seat", "example-seat", "--", "--model", "m"},
		"s.1":         {"--cwd", "/x", "--seat=s.1"},
		"":            {"--", "--seat", "after-dash"},
	}
	for want, args := range cases {
		if got := launchSeat(args); got != want {
			t.Errorf("launchSeat(%q) = %q, want %q", args, got, want)
		}
	}
	for _, args := range [][]string{{"--seat", "../keys/x"}, {"--seat"}, {"--seat="}, {"--print"}} {
		if got := launchSeat(args); got != "" {
			t.Errorf("launchSeat(%q) = %q, want none", args, got)
		}
	}
}
