package landremedy

import (
	"strings"
	"testing"
)

func TestEveryRowRendersWithNoFieldLeft(t *testing.T) {
	if len(table) < 15 {
		t.Fatalf("remedies.json loaded %d rows", len(table))
	}
	for code := range table {
		got := Next(code, strings.Repeat("c", 40), "refs/heads/main")
		if got == "" || strings.Contains(got, "%(") {
			t.Errorf("%s renders %q", code, got)
		}
	}
}
