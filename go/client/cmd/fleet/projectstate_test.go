package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestProjectStateRefusesMutationAndUnboundFront(t *testing.T) {
	for _, tc := range []struct {
		verb string
		args []string
	}{
		{"roots", []string{"apply"}},
		{"roots", []string{"rollback"}},
		{"team", []string{"set", "alpha"}},
		{"team", []string{"--sock", "/fixture/socket", "--key-file", "/fixture/key", "set"}},
		{"team", []string{"--sock", "/fixture/socket", "--key-file", "/fixture/key", "seed"}},
		{"team", []string{"--sock", "/fixture/socket", "--key-file", "/fixture/key", "history"}},
		{"team", []string{"--sock", "/fixture/socket", "--key-file", "/fixture/key", "capacity"}},
		{"team", []string{"seed", "--apply"}},
		{"roots", []string{"plan", "alpha"}},
		{"team", []string{"--sock", "relative", "--key-file", "/fixture/key", "alpha"}},
	} {
		var out, err bytes.Buffer
		code := projectState(tc.verb, tc.args, &out, &err)
		if code != 2 || out.Len() != 0 || !strings.Contains(err.String(), "basic read only") {
			t.Fatalf("%s %v => code %d out %q err %q", tc.verb, tc.args, code, out.String(), err.String())
		}
	}
}
