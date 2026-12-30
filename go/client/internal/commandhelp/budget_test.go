package commandhelp

import (
	"strings"
	"testing"
	"unicode/utf8"
)

func TestHelpDefaults(t *testing.T) {
	if got := DefaultBudget(); got != (Budget{Bytes: 8192, Lines: 80}) {
		t.Fatalf("default budget = %+v, want {8192 80}", got)
	}
	if got := LocalBudget(); got != DefaultBudget() {
		t.Fatalf("local budget = %+v, want default %+v", got, DefaultBudget())
	}
}

func TestHelpBudgetPlantAndTuning(t *testing.T) {
	b := Budget{256, 4}
	for _, plant := range []string{strings.Repeat("oversized ", 200), strings.Repeat("row\n", 200), strings.Repeat("界", 200), strings.Repeat("x\n", 3) + strings.Repeat("y", 300)} {
		if b.Fits(plant) {
			t.Fatal("oversized plant was not detected")
		}
		got := b.Render(plant)
		if !b.Fits(got) || !utf8.ValidString(got) || !strings.Contains(got, "Help abbreviated") {
			t.Fatalf("bad bounded page: %+v %q", Measure(got), got)
		}
	}
	page := "usage: fleet example\nhelp\n"
	if b.Render(page) != page {
		t.Fatal("fitting page changed")
	}
}
