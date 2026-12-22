package main

import (
	"os"
	"os/exec"
	"strings"
	"testing"
)

// "fleet upgrade" and "fleet update" are what a person types first: they were "unknown command (typo or unavailable)".
func TestUpdateIsAnsweredWithTheCommandThatDoesIt(t *testing.T) {
	if words := os.Getenv("UPDATE_WORDS"); words != "" {
		f := strings.Fields(words)
		diagnose(&routeTable{Routes: map[string]string{"fleet seat list": "new", "fab test": "new"}}, t.TempDir(), f[0], f[1:])
		return
	}
	for _, words := range []string{"fleet upgrade", "fleet update", "fab upgrade", "fleet update v0.1.2"} {
		cmd := exec.Command(os.Args[0], "-test.run=^TestUpdateIsAnsweredWithTheCommandThatDoesIt$")
		cmd.Env = append(os.Environ(), "UPDATE_WORDS="+words)
		out, err := cmd.CombinedOutput()
		if cmd.ProcessState.ExitCode() != 3 || !strings.Contains(string(out), "run `fleet-upgrade`") || strings.Contains(string(out), "typo") {
			t.Errorf("%s: %v\n%s", words, err, out)
		}
	}
	for _, product := range []string{"fleet", "fab"} {
		if page := productHelp(&routeTable{Routes: map[string]string{}}, t.TempDir(), product); !strings.Contains(page, "To update Fleet and Fab: fleet-upgrade") {
			t.Errorf("%s --help does not say how to update:\n%s", product, page)
		}
	}
}

// init-local said "nothing changed" while Fab ran on from the release before the update.
func TestInitLocalNamesAFabdFromAnotherRelease(t *testing.T) {
	was := initLocalProcesses
	defer func() { initLocalProcesses = was }()
	initLocalProcesses = func() string {
		return "    1 /sbin/init\n 2893 /h/runtime/releases/0ld/bin/fabd --state-root /h/.fab/fabd serve\n   77 /h/runtime/releases/0ld/bin/fabd --state-root /other serve\n"
	}
	if pid, runs := olderFabd("/h/.fab/fabd", "/h/runtime/releases/new"); pid != "2893" || runs != "0ld" {
		t.Errorf("another release's fabd: pid %q of %q", pid, runs)
	}
	if pid, _ := olderFabd("/h/.fab/fabd", "/h/runtime/releases/0ld"); pid != "" {
		t.Errorf("our own release's fabd is told as older: %s", pid)
	}
	if pid, _ := olderFabd("/none", "/h/runtime/releases/new"); pid != "" {
		t.Errorf("another state root's fabd: %s", pid)
	}
}
