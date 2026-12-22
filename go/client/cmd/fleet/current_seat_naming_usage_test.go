package main

import (
	"io"
	"os"
	"strings"
	"testing"
)

func TestSeatNamesLocalUsageDescribesProjectFamilyCanon(t *testing.T) {
	usage := localUsage("fleet seat names")
	for _, want := range []string{
		"usage: fleet seat names [--check] [--json]",
		"<project>-<family>",
		"seats.name_families",
		"morph-kimik31 is <project>-kimi",
		"<current>: differs from pattern <canonical> (kept)",
		"owner-chosen names set with fleet seat rename as KEPT (not drift)",
		"<current> -> UNKNOWN (<why>)",
		"nothing renames an existing seat",
		"fleet seat add, a seat's first fleet seat spawn and fleet chat seat rename refuse a new name off the canon",
	} {
		if !strings.Contains(usage, want) {
			t.Errorf("localUsage(\"fleet seat names\") missing %q:\n%s", want, usage)
		}
	}
	for _, retired := range []string{
		"<provider>-<account short>-<model>",
		"account table proposes",
		"unbound seat is UNKNOWN",
		"rename at next relaunch",
		"relaunch",
	} {
		if strings.Contains(usage, retired) {
			t.Errorf("localUsage(\"fleet seat names\") still mentions retired text %q:\n%s", retired, usage)
		}
	}

	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	orig := os.Stdout
	os.Stdout = w
	ok := commandUsage("fleet seat names", []string{"--help"})
	_ = w.Close()
	os.Stdout = orig
	out, err := io.ReadAll(r)
	_ = r.Close()
	if err != nil {
		t.Fatal(err)
	}
	if !ok {
		t.Fatal("commandUsage(\"fleet seat names\", [\"--help\"]) returned false, want true")
	}
	rendered := string(out)
	if !strings.Contains(rendered, "<project>-<family>") || !strings.Contains(rendered, "morph-kimik31") {
		t.Errorf("rendered --help output missing updated canon:\n%s", rendered)
	}
	if strings.Contains(rendered, "<provider>-<account short>-<model>") {
		t.Errorf("rendered --help output still contains retired account-short canon:\n%s", rendered)
	}
	if strings.Contains(rendered, "relaunch") {
		t.Errorf("rendered --help output still promises a relaunch rename:\n%s", rendered)
	}
}
