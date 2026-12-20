package main

import (
	"strings"
	"testing"
)

// An OpenCode seat's plugin asks with the event "opencode:PreToolUse" and the CLI's own tool name. On a dead socket the
// always-hold denials read its shell as Bash, so a forced push is held; an ordinary call runs.
func TestDeadSocketHoldsReadAnOpenCodeShellAsBash(t *testing.T) {
	holds := `{"format": "fleet-hook-holds/1", "holds": [{"name": "t-push", "event": "PreToolUse",
 "when": [{"field": "tool_name", "in": ["Bash"]}, {"field": "tool_input.command", "in": ["git push --force"]}],
 "stderr": "no force push\n"}]}`
	_, sockPath := deadSocket(t, holds)
	ask := func(tool, command string) (string, string, int) {
		call := `{"hook_event_name":"PreToolUse","session_id":"ses_1","tool_name":"` + tool + `","tool_input":{"command":"` + command + `"}}`
		return runCLI(t, call, "hook", "--event", "opencode:PreToolUse", "--sock", sockPath, "--timeout", "500")
	}
	for _, tool := range []string{"shell", "bash"} {
		if out, errOut, rc := ask(tool, "git push --force"); rc != 2 || errOut != "no force push\n" {
			t.Fatalf("opencode %s force push on a dead socket: rc=%d stdout=%q stderr=%q; want held", tool, rc, out, errOut)
		}
	}
	if out, errOut, rc := ask("shell", "ls"); rc == 2 || strings.Contains(out, "deny") {
		t.Fatalf("an ordinary opencode shell call: rc=%d stdout=%q stderr=%q; want unheld", rc, out, errOut)
	}
}
