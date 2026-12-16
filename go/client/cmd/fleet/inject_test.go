package main

import "testing"

func TestInjectReadsStdinOnlyWhenNoTextIsInline(t *testing.T) {
	for _, tc := range []struct {
		args  []string
		wants bool
	}{
		{nil, true},
		{[]string{"--hook-json"}, true},
		{[]string{"--json", "--project", "fleet"}, true},
		{[]string{"--explain", "some text"}, false},
		{[]string{"--project", "fleet", "some text"}, false},
		{[]string{"--use-report", "--hours", "6"}, false},
		{[]string{"--help"}, false},
		{[]string{"-h"}, false},
	} {
		if got := injectWantsStdin(tc.args); got != tc.wants {
			t.Errorf("%q: wants stdin = %v, want %v", tc.args, got, tc.wants)
		}
	}
}

func TestReflexInjectAndInjectbudgetAreServedHere(t *testing.T) {
	for _, verb := range []string{"fleet reflex", "fleet inject", "fleet injectbudget"} {
		if routeHandlers[verb] == nil {
			t.Errorf("%s has no native route handler", verb)
		}
	}
}
