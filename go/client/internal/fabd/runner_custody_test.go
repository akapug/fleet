package fabd

import (
	"regexp"
	"testing"
)

// A lost result may be the first record after submit: gen 1 node_of must
// obtain a logical host even without the launch banner (landfast:440).
func TestLostFooterWithoutPlacementStillNamesWithdrawalHost(t *testing.T) {
	t.Setenv(UnknownExitEnv, "90")
	nodeOf := regexp.MustCompile(`\bLOG: ([A-Za-z0-9][A-Za-z0-9._-]*):~/fab/logs/`)
	for _, node := range []string{"", "node-b"} {
		want := node
		if want == "" {
			want = "fabd"
		}
		footer := LostFooter("job_14259b6cc8ec4b128614d09e", node)
		match := nodeOf.FindStringSubmatch(footer)
		if match == nil || match[1] != want {
			t.Fatalf("node_of reads %v, want %q: %s", match, want, footer)
		}
	}
}
