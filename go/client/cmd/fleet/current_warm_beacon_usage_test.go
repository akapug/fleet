package main

import (
	"strings"
	"testing"
)

func TestChatWaitUsageTeachesTheWarmBeaconAndKeepsTheOneShotForVendors(t *testing.T) {
	usage := localUsage("fleet chat wait")
	warm := "Monitor(command: \"fleet chat wait --seat S --replace --follow\", description: \"inbox beacon\", timeout_ms: 1800000)"
	for _, want := range []string{
		warm,
		"nothing re-arms per row",
		"arm the same Monitor again when it reports its timeout, or when a line beside one of your calls asks you to renew it (it replaces the old watch and saves the empty turn a timeout costs)",
		"beacons.arm_recipes",
		"a vendor CLI) arms the one-shot: `fleet chat wait --seat S` as a Bash run_in_background task",
		"re-arm once per wake",
	} {
		if !strings.Contains(usage, want) {
			t.Fatalf("fleet chat wait --help lacks %q:\n%s", want, usage)
		}
	}
	if strings.Contains(usage, "the one-shot above is the beacon") {
		t.Fatalf("fleet chat wait --help still calls the one-shot the beacon:\n%s", usage)
	}
}
