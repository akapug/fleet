package main

import (
	"reflect"
	"testing"
)

func TestWorkTimeoutIsTheClientsOwnWait(t *testing.T) {
	args, ms, err := takeWorkTimeout([]string{"--all", "--timeout", "60000", "--json"})
	if err != nil || ms != 60000 || !reflect.DeepEqual(args, []string{"--all", "--json"}) {
		t.Fatalf("args %q ms %d err %v", args, ms, err)
	}
	args, ms, err = takeWorkTimeout([]string{"--all"})
	if err != nil || ms != 0 || !reflect.DeepEqual(args, []string{"--all"}) {
		t.Fatalf("none given: args %q ms %d err %v", args, ms, err)
	}
	args, ms, err = takeWorkTimeout([]string{"push", "msg", "--", "--timeout", "5"})
	if err != nil || ms != 0 || !reflect.DeepEqual(args, []string{"push", "msg", "--", "--timeout", "5"}) {
		t.Fatalf("a literal after -- stays a word: args %q ms %d err %v", args, ms, err)
	}
	for _, bad := range [][]string{{"--timeout"}, {"--timeout", "0"}, {"--timeout", "-5"}, {"--timeout", "soon"}} {
		if _, _, err := takeWorkTimeout(bad); err == nil {
			t.Errorf("%q: refused, never sent on", bad)
		}
	}
}
