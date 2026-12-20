package main

import (
	"path/filepath"
	"strings"
	"testing"
)

// An agy seat's hook line execs the client (rust/crates/fleetd-seats/src/seathooks.rs HookLine::agy), so one agy
// hook call is one process and the client's own miss is what agy reads; agy reads any nonzero exit as a deny.
// Every other event keeps the non-blocking exit 1.
func TestHookMissOnAgyEventIsItsNeutralAnswer(t *testing.T) {
	sockPath := filepath.Join(t.TempDir(), "gone", "run", "fleetd.sock")
	for event, want := range map[string]string{
		"agy:PreToolUse":    `{"decision": "ask"}` + "\n",
		"agy:Stop":          `{"decision": ""}` + "\n",
		"agy:PostToolUse":   "{}\n",
		"agy:SessionStart":  "{}\n",
		"agy:PreInvocation": "{}\n",
	} {
		out, errOut, rc := runCLI(t, `{"conversationId":"c-1"}`, "hook", "--event", event, "--sock", sockPath, "--timeout", "500")
		if rc != 0 || out != want || !strings.Contains(errOut, "fleetc: dial ") {
			t.Fatalf("%s miss: rc=%d stdout=%q stderr=%q; want exit 0 and %q", event, rc, out, errOut, want)
		}
	}
	claude := `{"hook_event_name":"PreToolUse","session_id":"s-1","tool_name":"Bash","tool_input":{"command":"ls"}}`
	if out, errOut, rc := runCLI(t, claude, "hook", "--sock", sockPath, "--timeout", "500"); rc != 1 || out != "" {
		t.Fatalf("a Claude call's miss: rc=%d stdout=%q stderr=%q; want the plain exit 1", rc, out, errOut)
	}
}
