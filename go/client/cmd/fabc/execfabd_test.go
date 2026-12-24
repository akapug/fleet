package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// fab src and fab mirror status run the fabd beside the client's real path with their own words, never python3.
func TestMirrorReadersRunTheReleasesFabd(t *testing.T) {
	if os.Getenv("EXECFABD_CHILD") != "" {
		argv := strings.Fields(os.Getenv("EXECFABD_CHILD"))
		if argv[0] == "src" {
			os.Exit(cmdSource(argv[1:]))
		}
		os.Exit(cmdMirror(argv[1:]))
	}
	self, err := os.Executable()
	if err != nil {
		t.Fatal(err)
	}
	raw, err := os.ReadFile(self)
	if err != nil {
		t.Fatal(err)
	}
	bin := filepath.Join(t.TempDir(), "bin")
	if err := os.MkdirAll(bin, 0o755); err != nil {
		t.Fatal(err)
	}
	client := filepath.Join(bin, "fabc-client")
	if err := os.WriteFile(client, raw, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(bin, "fabd"), []byte("#!/bin/sh\necho \"fabd $*\"\nexit 7\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	for _, words := range []string{"src log --oneline main", "mirror status --json"} {
		cmd := exec.Command(client, "-test.run=^TestMirrorReadersRunTheReleasesFabd$")
		cmd.Env = append(os.Environ(), "EXECFABD_CHILD="+words)
		out, _ := cmd.CombinedOutput()
		if got := strings.TrimSpace(string(out)); got != "fabd "+words || cmd.ProcessState.ExitCode() != 7 {
			t.Errorf("fab %s: exit %d, %q; want fabd's own answer", words, cmd.ProcessState.ExitCode(), got)
		}
	}
}
