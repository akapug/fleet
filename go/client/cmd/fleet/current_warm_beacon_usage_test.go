package main

import (
	"strings"
	"testing"
)

func TestChatWaitUsageTeachesTheOneShotAndKeepsFollowAsOptIn(t *testing.T) {
	usage := localUsage("fleet chat wait")
	for _, want := range []string{
		"`fleet chat wait --seat S` as a harness background task",
		"re-arm once per wake",
		"a Monitor on Claude Code",
		"nothing in Fleet asks for it",
		"follow_not_this_seats_beacon",
	} {
		if !strings.Contains(usage, want) {
			t.Fatalf("fleet chat wait --help lacks %q:\n%s", want, usage)
		}
	}
	for _, gone := range []string{"timeout_ms", "a vendor CLI) arms the one-shot", "renew it", "beacons.arm_recipes", "beacons.lease_s"} {
		if strings.Contains(usage, gone) {
			t.Fatalf("fleet chat wait --help still teaches %q:\n%s", gone, usage)
		}
	}
}
