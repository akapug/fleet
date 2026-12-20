package main

import (
	"strings"
	"testing"
)

func TestCurrentKeeperAndGateTextNameNoPriorScript(t *testing.T) {
	for name, text := range map[string]string{"ciUsage": ciUsage, "gateUsage": gateUsage} {
		for _, prior := range []string{"land/keeper.py", "fabd/gate.py"} {
			if strings.Contains(text, prior) {
				t.Errorf("%s names prior's %s: %q", name, prior, text)
			}
		}
	}
	if !strings.Contains(ciUsage, "fleetd tick ci_trunk") {
		t.Errorf("ciUsage does not name current's keeper (fleetd tick ci_trunk): %q", ciUsage)
	}
	if !strings.Contains(gateUsage, "gate_run.rs") {
		t.Errorf("gateUsage does not name current's gate front (gate_run.rs): %q", gateUsage)
	}
}
