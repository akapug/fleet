package main

import (
	"strings"
	"testing"
)

func TestStoreResolveExplicitTextAlwaysWinsOverStdin(t *testing.T) {
	for _, tc := range []struct {
		args  []string
		wants bool
	}{
		{[]string{"resolve"}, true},
		{[]string{"resolve", " \t"}, true},
		{[]string{"resolve", "--project", "orchard"}, true},
		{[]string{"resolve", "--"}, true},
		{[]string{"resolve", "--", " \t"}, true},
		{[]string{"resolve", "--project", "orchard", "--"}, true},
		{[]string{"resolve", "--project"}, false},
		{[]string{"resolve", "--project", "orchard", "--project", "other"}, false},
		{[]string{"resolve", "--", "--project", "orchard", "--project", "other"}, false},
		{[]string{"resolve", "--", "--act"}, false},
		{[]string{"resolve", "--", "--"}, false},
		{[]string{"resolve", "owlery"}, false},
		{[]string{"resolve", "--project", "orchard", "owlery"}, false},
		{[]string{"resolve", "--act", "fab test"}, false},
		{[]string{"resolve", "--act"}, true},
		{[]string{"get", "owl-rule"}, false},
		{nil, false},
	} {
		if got := storeNeedsStdin(tc.args); got != tc.wants {
			t.Errorf("%q: needs stdin = %v, want %v", tc.args, got, tc.wants)
		}
	}
}

func TestOnlyPortedStoreVerbsAreRoutable(t *testing.T) {
	for _, verb := range []string{"list", "get", "counts", "resolve", "pinned", "keywords", "gates", "gloss",
		"add", "revise", "confirm", "warrant", "evidence", "supersede", "retire", "demote", "pin", "rescope", "lint",
		"reject", "xrev-clear", "practice", "events", "noise", "doctor", "miss", "whispers", "coverage"} {
		if routeHandlers["fleet store "+verb] == nil {
			t.Errorf("store %s has no native route handler", verb)
		}
	}
}

func TestStoreWriteIDNamesTheCheck(t *testing.T) {
	for args, want := range map[string]string{
		"add premise my-entry | a statement | kw": "my-entry",
		"revise my-entry --type prior":           "my-entry",
		"supersede 2026-01-01T00:00:00Z old-id new-id": "new-id",
		"retire my-entry because reasons":              "my-entry",
		"keywords my-entry --add kw":                   "my-entry",
	} {
		id, write := storeWriteID(strings.Fields(args))
		if !write || id != want {
			t.Fatalf("%q: got (%q, %v), want (%q, true)", args, id, write, want)
		}
	}
	for _, args := range []string{"get my-entry", "list", "resolve some text", "add premise"} {
		if _, write := storeWriteID(strings.Fields(args)); write && args != "add premise" {
			t.Fatalf("%q: a read named a write", args)
		}
	}
	if _, write := storeWriteID([]string{"add", "premise"}); write {
		t.Fatal("add with no body named a write id")
	}
}
