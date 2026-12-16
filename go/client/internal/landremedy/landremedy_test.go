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

func TestAttachAddsOneStep(t *testing.T) {
	got := Attach("CLIENT_BINDING_MISMATCH", "what is wrong", "", "")
	if !strings.HasPrefix(got, "what is wrong"+Join) || strings.Count(got, Join) != 1 {
		t.Fatalf("attach: %q", got)
	}
	if Attach("CLIENT_BINDING_MISMATCH", got, "", "") != got {
		t.Fatal("a second attach added a second step")
	}
	if Attach("NO_SUCH_CODE", "words", "", "") != "words" {
		t.Fatal("a code with no row grew a step")
	}
}
