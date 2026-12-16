package main

import (
	"os"
	"strings"
	"testing"
)

// A saved timer argv may enter the authenticated client instead of the native Python timer.
// The unit marker must survive that transport; an unmarked operator invocation remains explicit.
func TestUpstreamWatchRPCCarriesTimerIdentity(t *testing.T) {
	for _, test := range []struct {
		name   string
		marker string
		args   []string
		want   string
		direct bool
	}{
		{name: "scheduled service", marker: "fleet-upstream-watch", want: "upstream-watch run --scheduled"},
		{name: "already marked", marker: "fleet-upstream-watch", args: []string{"--scheduled"}, want: "upstream-watch run --scheduled"},
		{name: "explicit operator", want: "upstream-watch run"},
		{name: "other service is explicit", marker: "an-explicit-invocation", want: "upstream-watch run"},
		{name: "saved scheduled direct CLI", marker: "fleet-upstream-watch", want: "upstream-watch run --scheduled", direct: true},
		{name: "explicit direct CLI", want: "upstream-watch run", direct: true},
	} {
		t.Run(test.name, func(t *testing.T) {
			// A long test-name path exceeds Linux's Unix-socket address limit.
			dir, err := os.MkdirTemp("", "fleet-watch-")
			if err != nil {
				t.Fatal(err)
			}
			t.Cleanup(func() { _ = os.RemoveAll(dir) })
			socket, request, stop := fakeCliRun(t, dir)
			defer stop()
			t.Setenv("FLEETD_KEY_FILE", "")
			t.Setenv("FLEETD_SCHEDULED", test.marker)
			key := writeSeatKey(t)
			if test.direct {
				words := append([]string{"upstream-watch", "run"}, test.args...)
				_, err = cliCallKey(socket, words, false, nil, key, cliCallTimeout)
				if err != nil {
					t.Fatalf("direct upstream-watch: %v", err)
				}
			} else {
				args := append([]string{"run", "--key-file", key}, test.args...)
				answer := serveCLI("upstream-watch")(args, routeCall{socket: socket})
				if !answer.served || answer.exit != 0 || answer.miss != nil {
					t.Fatalf("upstream-watch: %+v", answer)
				}
			}
			_, words := provedKey(t, request)
			if got := strings.Join(words, " "); got != test.want {
				t.Fatalf("forwarded words %v, want %q", words, test.want)
			}
		})
	}
}
