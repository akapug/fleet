package main

import (
	"io"
	"os"
	"strings"
	"testing"
)

func TestChatAckLocalUsageNamesItsEvidenceFlags(t *testing.T) {
	usage := localUsage("fleet chat ack")
	for _, want := range []string{
		"usage: fleet chat ack",
		"--reply ROWID",
		"--sha SHA",
		"--task ID",
		"[ACT]",
	} {
		if !strings.Contains(usage, want) {
			t.Errorf("localUsage(\"fleet chat ack\") missing %q:\n%s", want, usage)
		}
	}

	// The path the product takes: `fleet chat ack --help` prints this page, so what a
	// seat reads must be the same page, not a second copy of it.
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	orig := os.Stdout
	os.Stdout = w
	ok := commandUsage("fleet chat ack", []string{"--help"})
	_ = w.Close()
	os.Stdout = orig
	out, err := io.ReadAll(r)
	_ = r.Close()
	if !ok {
		t.Fatal("commandUsage(\"fleet chat ack\", [\"--help\"]) returned false, want true")
	}
	if rendered := string(out); !strings.Contains(rendered, "--reply ROWID") ||
		!strings.Contains(rendered, "--sha SHA") || !strings.Contains(rendered, "--task ID") {
		t.Errorf("rendered --help omits an evidence flag:\n%s", rendered)
	}
}
