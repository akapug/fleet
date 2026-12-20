package main

import "testing"

// landNativeRead takes only the argv this file serves; every other argv, a refusal or a subverb it does not know included,
// is the lander's, exec'd whole (the command-feedback transport witness: `fleet land show` reaches the script).
func TestLandTakesOnlyTheReadsItServes(t *testing.T) {
	noEnv := func(string) string { return "" }
	for _, c := range []struct {
		spelling string
		args     []string
		native   bool
	}{
		{"fleet land", []string{"--help"}, true},
		{"fab land", []string{"help", "x"}, true},
		{"fleet land", []string{"report"}, true},
		{"fleet land", []string{"report", "--json", "--repo", "r"}, true},
		{"fab land", []string{"trains", "--last", "3", "--json"}, true},
		{"fleet land", nil, false},
		{"fleet land", []string{"--apply"}, false},
		{"fleet land", []string{"batch", "a", "--apply"}, false},
		{"fleet land", []string{"withdraw", "t", "--because", "x"}, false},
		{"fleet land", []string{"check", "--all"}, false},
		{"fleet land", []string{"revert", "sha"}, false},
		{"fleet land", []string{"on-main", "t"}, false},
		{"fleet land", []string{"show"}, false},
		{"fleet land", []string{"status"}, false},
		{"fleet land", []string{"report", "--fix"}, false},
		{"fleet land", []string{"report", "--last", "3"}, false},
		{"fleet land", []string{"trains", "--last", "x"}, false},
		{"fleet land", []string{"trains", "--last"}, false},
		{"fab land", []string{"status", "op"}, false},
		{"fab land", []string{"report", "--tip=x"}, false},
		{"fleet plainland", nil, false},
		{"fleet plainland", []string{"--help"}, false},
		{"fab landmerge", []string{"--help"}, false},
	} {
		if got := landNativeRead(c.spelling, c.args, noEnv, "") != nil; got != c.native {
			t.Errorf("%s %q: native %v, want %v", c.spelling, c.args, got, c.native)
		}
	}
	bound := func(name string) string {
		if name == "FABD_SOCKET" {
			return "/s"
		}
		return ""
	}
	if landNativeRead("fab land", []string{"report"}, bound, "") != nil {
		t.Errorf("fab land report with a bound fabd is fabd's land job, the lander's to hand on")
	}
	if landNativeRead("fab land", []string{"report", "--via-fabd"}, bound, "") != nil {
		t.Errorf("--via-fabd is no report flag: the lander refuses it")
	}
	if landNativeRead("fab land", []string{"--help"}, bound, "") == nil {
		t.Errorf("a help ask answers before the fabd forms, as the lander does")
	}
}
