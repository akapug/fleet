package main


import (
	"strings"
	"testing"
)

func TestChatReadUnknownSearchFlagNamesTheSearchVerb(t *testing.T) {
	for _, tc := range []struct {
		flag string
		args []string
	}{
		{"--grep", []string{"--room", "r", "--grep", "needle"}},
		{"--grep", []string{"--room", "r", "--grep=needle"}},
		{"--search", []string{"--room", "r", "--search", "needle"}},
		{"--find", []string{"--room", "r", "--find", "needle"}},
	} {
		_, _, _, _, _, errMsg := parseChatReadArgs(tc.args)
		if errMsg == "" {
			t.Fatalf("%v: want a refusal, got none", tc.args)
		}
		if !strings.Contains(errMsg, "unknown flag "+tc.flag) {
			t.Errorf("%v: the refusal still names the flag: %q", tc.args, errMsg)
		}
		if !strings.Contains(errMsg, "fleet chat search PATTERN --room ROOM") {
			t.Errorf("%v: the refusal names the existing search verb: %q", tc.args, errMsg)
		}
	}
	// Another unknown flag is not a search: it keeps the plain answer.
	_, _, _, _, _, errMsg := parseChatReadArgs([]string{"--room", "r", "--zz-made-up"})
	if errMsg == "" || strings.Contains(errMsg, "fleet chat search") {
		t.Fatalf("a non-search unknown flag keeps the plain refusal: %q", errMsg)
	}
}
