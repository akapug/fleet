package main

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// A call fleetc-hook sent and lost is judged here and never asked again: exit 0 and a counted row for a front that did
// not answer, the loud non-blocking miss for a body that crashed. No socket stands, so a dial would say so.
func TestLostHookCallIsJudgedWithoutAsking(t *testing.T) {
	bin := buildClient(t)
	for code, want := range map[string]int{"call_failed": 0, "hook_deadline": 0, "hook_failed": 1} {
		state := t.TempDir()
		cmd := exec.Command(bin, "hook", "--sock", filepath.Join(state, "run", "fleetd.sock"), "--timeout", "2000", "--lost", code)
		cmd.Env = []string{"PATH=" + os.Getenv("PATH"), "HOME=" + state}
		cmd.Stdin = strings.NewReader(`{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"ls"}}`)
		out, _ := cmd.CombinedOutput()
		if got := cmd.ProcessState.ExitCode(); got != want {
			t.Errorf("%s: exit %d, want %d: %s", code, got, want, out)
		}
		if strings.Contains(string(out), "dial") {
			t.Errorf("%s: it asked the front: %s", code, out)
		}
	}
}
