package main

import (
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
)

// The document fleetd/hooks/holds.py publishes at the default spawn budget (width 0), in its shape; the tool names are the
// test's data, never the client's.
const nestedHoldStderr = "[fleet argv-guard] BLOCKED: a nested spawn (synthetic reason)\n"
const publishedHolds = `{"format": "fleet-hook-holds/1", "holds": [{"name": "nested-spawn", "event": "PreToolUse",
 "when": [{"field": "tool_name", "in": ["Agent", "Task", "Workflow"]}, {"field": "agent_id", "nonblank": true}],
 "stderr": "[fleet argv-guard] BLOCKED: a nested spawn (synthetic reason)\n"}], "undecided": []}`

func deadSocket(t *testing.T, holds string) (state, sockPath string) {
	t.Helper()
	state = t.TempDir()
	sockPath = filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(sockPath), 0o700); err != nil {
		t.Fatal(err)
	}
	// A served estate: fleetd/storage.py's store file, which a restart leaves.
	// A socket gone inside one is a restart and fails open; a root holding no
	// store is no estate at all and its miss exits 1 instead (task/11908).
	if err := os.WriteFile(filepath.Join(state, "state.sqlite3"), []byte("store"), 0o600); err != nil {
		t.Fatal(err)
	}
	if holds != "" {
		if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(holds), 0o600); err != nil {
			t.Fatal(err)
		}
	}
	return state, sockPath
}

const nestedSpawn = `{"hook_event_name":"PreToolUse","session_id":"t-1","tool_name":"Agent","agent_id":"child-1","tool_input":{"prompt":"x"}}`

// A Claude Code seat reads a held PreToolUse call's refusal as the reason itself: the JSON deny decision, exit 0. Exit 2
// there reads "hook error: [<the whole hook command>]: <why>" and a code-mode summary cuts the reason off (meta 12-02).
// Any other caller, and Claude Code's other events, keep exit 2 with the hold's own stderr.
func TestDeadSocketHoldReachesClaudeCodeAsItsReason(t *testing.T) {
	_, sockPath := deadSocket(t, publishedHolds)
	for _, marks := range [][]string{{"CLAUDECODE=1"}, {"CLAUDE_CODE_SESSION_ID=s-1"}, {"FLEET_AGENT_HARNESS=claude"}} {
		out, errOut, rc := runCLIEnv(t, marks, nestedSpawn, "hook", "--sock", sockPath, "--timeout", "500")
		var got struct {
			Hook map[string]string `json:"hookSpecificOutput"`
		}
		if rc != 0 || json.Unmarshal([]byte(out), &got) != nil || got.Hook["permissionDecision"] != "deny" ||
			got.Hook["hookEventName"] != "PreToolUse" ||
			got.Hook["permissionDecisionReason"] != strings.TrimSpace(nestedHoldStderr) {
			t.Fatalf("%v: a held spawn: rc=%d stdout=%q stderr=%q; want Claude's JSON deny carrying the hold's reason", marks, rc, out, errOut)
		}
	}
	out, errOut, rc := runCLIEnv(t, []string{"CLAUDECODE=1", "FLEET_AGENT_HARNESS=devin"}, nestedSpawn, "hook", "--sock", sockPath, "--timeout", "500")
	if rc != 2 || out != "" || errOut != nestedHoldStderr {
		t.Fatalf("a named non-Claude harness keeps exit 2: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
}

// A dead socket with the published file: a subagent's nested spawn refuses with the hold's own stderr and counts the miss
// with the hold named; an ordinary call, a main-thread spawn and a blank agent id stay the non-blocking miss.
func TestDeadSocketAppliesPublishedHolds(t *testing.T) {
	state, sockPath := deadSocket(t, publishedHolds)
	out, errOut, rc := runCLI(t, nestedSpawn, "hook", "--sock", sockPath, "--timeout", "500")
	if rc != 2 || out != "" || errOut != nestedHoldStderr {
		t.Fatalf("nested spawn on a dead socket: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "dial_failed" || rows[0]["detail"] != "held:nested-spawn" {
		t.Fatalf("a held miss is still counted, with the hold named: %v", rows)
	}
	for _, payload := range []string{
		`{"hook_event_name":"PreToolUse","tool_name":"Bash","agent_id":"child-1","tool_input":{"command":"true"}}`,
		`{"hook_event_name":"PreToolUse","tool_name":"Agent","tool_input":{"prompt":"x"}}`,
		`{"hook_event_name":"PreToolUse","tool_name":"Task","agent_id":"   "}`,
		`{"hook_event_name":"PreToolUse","tool_name":"Skill","agent_id":"child-1"}`,
		`{"hook_event_name":"SubagentStart","tool_name":"Agent","agent_id":"child-1"}`,
		`not json`,
	} {
		out, errOut, rc := runCLI(t, payload, "hook", "--sock", sockPath, "--timeout", "500")
		var head struct {
			Event string `json:"hook_event_name"`
		}
		_ = json.Unmarshal([]byte(payload), &head)
		if !isUnread(head.Event, out, errOut, rc) {
			t.Fatalf("ordinary call %s: rc=%d stdout=%q stderr=%q", payload, rc, out, errOut)
		}
	}
	if rows := counterRows(t, state); len(rows) != 7 || rows[6]["detail"] != nil {
		t.Fatalf("every unheld miss counted as before: %v", rows)
	}
	// The ok:false NO ANSWER holds the same, from the same file.
	live := t.TempDir()
	okSock, stop := fakeFleetd(t, live, "okfalse")
	defer stop()
	if err := os.WriteFile(filepath.Join(live, holdsFile), []byte(publishedHolds), 0o600); err != nil {
		t.Fatal(err)
	}
	out, errOut, rc = runCLI(t, nestedSpawn, "hook", "--sock", okSock, "--timeout", "500")
	if rc != 2 || errOut != nestedHoldStderr {
		t.Fatalf("ok:false nested spawn: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
}

// No file is a non-blocking miss logged loudly; corrupt, wrong-format, or
// unreadable holds documents fail closed (exit 2) so holds cannot be bypassed.
func TestUnreadHoldsFailClosedWhenCorruptAndAbsentIsLoud(t *testing.T) {
	state, sockPath := deadSocket(t, "")
	out, errOut, rc := runCLI(t, nestedSpawn, "hook", "--sock", sockPath, "--timeout", "500")
	if !isUnread("PreToolUse", out, errOut, rc) {
		t.Fatalf("absent: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	logged := counterRows(t, state)
	detail, _ := logged[0]["detail"].(string)
	if !strings.Contains(detail, "NO always-hold denials applied") {
		t.Fatalf("absent: the log line must say nothing was held: %q", detail)
	}

	for name, doc := range map[string]string{
		"another format": `{"format": "fleet-hook-holds/9", "holds": []}`,
		"not json":       `{"format": `,
		"unknown clause": strings.Replace(publishedHolds, `"nonblank": true`, `"matches": "c.*"`, 1),
	} {
		state, sockPath := deadSocket(t, doc)
		out, errOut, rc := runCLI(t, nestedSpawn, "hook", "--sock", sockPath, "--timeout", "500")
		if rc != 2 || out != "" || !strings.Contains(errOut, "[fleet holds] BLOCKED:") {
			t.Fatalf("%s: rc=%d stdout=%q stderr=%q", name, rc, out, errOut)
		}
		logged := counterRows(t, state)
		detail, _ := logged[0]["detail"].(string)
		if !strings.Contains(detail, "NO always-hold denials applied") && !strings.Contains(detail, "were not applied") {
			t.Fatalf("%s: the log line must say nothing was held: %q", name, detail)
		}
		if !strings.Contains(detail, "the call is blocked") || strings.Contains(detail, "runs unchecked") {
			t.Fatalf("%s: a corrupt document must not claim the call ran unchecked: %q", name, detail)
		}
		if rows := counterRows(t, state); len(rows) != 1 || rows[0]["why"] != "dial_failed" {
			t.Fatalf("%s: still counted: %v", name, rows)
		}
	}
}

// A holds file that exists but cannot be read for a reason other than ENOENT (here: the path is a directory) is as
// corrupt as a bad document: the client cannot prove nothing is held, so it blocks instead of running the call
// unchecked. Only true absence is the loud, non-blocking miss.
func TestUnreadableHoldsFileFailsClosed(t *testing.T) {
	state, sockPath := deadSocket(t, "")
	if err := os.Mkdir(filepath.Join(state, holdsFile), 0o700); err != nil {
		t.Fatal(err)
	}
	out, errOut, rc := runCLI(t, nestedSpawn, "hook", "--sock", sockPath, "--timeout", "500")
	if rc != 2 || out != "" || !strings.Contains(errOut, "[fleet holds] BLOCKED:") {
		t.Fatalf("unreadable holds: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	logged := counterRows(t, state)
	detail := ""
	if len(logged) == 1 {
		detail, _ = logged[0]["detail"].(string)
	}
	if len(logged) != 1 || !strings.Contains(detail, "NO always-hold denials applied") ||
		!strings.Contains(detail, "the call is blocked") || strings.Contains(detail, "runs unchecked") {
		t.Fatalf("unreadable holds: counted with the read failure and blocked, not unchecked: %v", logged)
	}
}

// A Cursor seat names its events Cursor's way (fleetd/hooks/cursor.py's EVENTS). On a miss each published hold applies to
// the Cursor spelling exactly as to fleet's: a hold keyed on the fleet event refuses the Cursor-named call, with Cursor's
// refusal answer on stdout where cursor.answer gives one. The table is this test's data, kept equal to cursor.py's by
// tests/fleetd/test_cursor_hooks.py.
func TestDeadSocketHoldsApplyToCursorEvents(t *testing.T) {
	const stderr = "[fleet argv-guard] BLOCKED: held (synthetic reason)\n"
	for cursorName, fleetName := range map[string]string{
		"preToolUse": "PreToolUse", "postToolUse": "PostToolUse", "beforeSubmitPrompt": "UserPromptSubmit",
		"stop": "Stop", "preCompact": "PreCompact", "sessionStart": "SessionStart", "sessionEnd": "SessionEnd",
		"subagentStop": "SubagentStop",
	} {
		holds := `{"format": "fleet-hook-holds/1", "holds": [{"name": "t-held", "event": "` + fleetName + `",
 "when": [{"field": "agent_id", "nonblank": true}], "stderr": "[fleet argv-guard] BLOCKED: held (synthetic reason)\n"}]}`
		state, sockPath := deadSocket(t, holds)
		payload := `{"hook_event_name":"` + cursorName + `","conversation_id":"c-1","agent_id":"child-1"}`
		out, errOut, rc := runCLI(t, payload, "hook", "--sock", sockPath, "--timeout", "500")
		want := ""
		switch fleetName {
		case "PreToolUse":
			want = `{"agent_message":"[fleet argv-guard] BLOCKED: held (synthetic reason)","permission":"deny","user_message":"[fleet argv-guard] BLOCKED: held (synthetic reason)"}` + "\n"
		case "Stop":
			want = `{"followup_message":"[fleet argv-guard] BLOCKED: held (synthetic reason)"}` + "\n"
		}
		if rc != 2 || errOut != stderr || out != want {
			t.Fatalf("%s (%s) on a dead socket: rc=%d stdout=%q stderr=%q; want held", cursorName, fleetName, rc, out, errOut)
		}
		if rows := counterRows(t, state); len(rows) != 1 || rows[0]["detail"] != "held:t-held" {
			t.Fatalf("%s: a held miss is counted with the hold named: %v", cursorName, rows)
		}
		// The same Cursor call with nothing the hold names stays the non-blocking miss.
		out, errOut, rc = runCLI(t, `{"hook_event_name":"`+cursorName+`","conversation_id":"c-1"}`, "hook", "--sock", sockPath, "--timeout", "500")
		if !isUnread(cursorName, out, errOut, rc) {
			t.Fatalf("%s unheld: rc=%d stdout=%q stderr=%q", cursorName, rc, out, errOut)
		}
	}
}

// A Cursor shell call reads as the Bash call it is: Cursor's Shell tool and its JSON-string tool_input are what a hold on
// Bash's command sees, and a corrupt holds file blocks a Cursor subagent's call as it blocks Claude's.
func TestDeadSocketCursorShellReadsAsBash(t *testing.T) {
	holds := `{"format": "fleet-hook-holds/1", "holds": [{"name": "t-push", "event": "PreToolUse",
 "when": [{"field": "tool_name", "in": ["Bash"]}, {"field": "tool_input.command", "in": ["git push --force"]}],
 "stderr": "no force push\n"}]}`
	_, sockPath := deadSocket(t, holds)
	for _, payload := range []string{
		`{"hook_event_name":"preToolUse","tool_name":"Shell","tool_input":"{\"command\":\"git push --force\"}"}`,
		`{"hook_event_name":"preToolUse","tool_name":"Shell","tool_input":{"command":"git push --force"}}`,
		`{"hook_event_name":"PreToolUse","tool_name":"Bash","tool_input":{"command":"git push --force"}}`,
	} {
		out, errOut, rc := runCLI(t, payload, "hook", "--sock", sockPath, "--timeout", "500")
		if rc != 2 || errOut != "no force push\n" {
			t.Fatalf("%s: rc=%d stdout=%q stderr=%q; want held", payload, rc, out, errOut)
		}
	}
	out, errOut, rc := runCLI(t, `{"hook_event_name":"preToolUse","tool_name":"Shell","tool_input":{"command":"ls"}}`,
		"hook", "--sock", sockPath, "--timeout", "500")
	if !isUnread("preToolUse", out, errOut, rc) {
		t.Fatalf("an ordinary Cursor shell call: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	_, corruptSock := deadSocket(t, "{not json")
	out, errOut, rc = runCLI(t, `{"hook_event_name":"preToolUse","tool_name":"Task","agent_id":"child-1"}`,
		"hook", "--sock", corruptSock, "--timeout", "500")
	var deny map[string]string
	if rc != 2 || !strings.Contains(errOut, "[fleet holds] BLOCKED:") || json.Unmarshal([]byte(out), &deny) != nil || deny["permission"] != "deny" {
		t.Fatalf("a Cursor subagent call with a corrupt holds file: rc=%d stdout=%q stderr=%q; want blocked", rc, out, errOut)
	}
}


// An agy or Devin seat's hook line names its event "agy:<Event>" / "devin:<Event>" (fleetd/seathooks.py). On a dead socket
// the always-hold denials read the call as the fleet call it is: agy's run_command line and Devin's exec command are what a
// hold on Bash's command sees. agy reads a nonzero exit as a deny, so its refusal is agy's own deny answer with exit 0.
func TestDeadSocketHoldsReadAgyAndDevinShellsAsBash(t *testing.T) {
	holds := `{"format": "fleet-hook-holds/1", "holds": [{"name": "t-push", "event": "PreToolUse",
 "when": [{"field": "tool_name", "in": ["Bash"]}, {"field": "tool_input.command", "in": ["git push --force"]}],
 "stderr": "no force push\n"}]}`
	_, sockPath := deadSocket(t, holds)
	agy := `{"hookEventName":"PreToolUse","conversationId":"c-1","toolCall":{"id":"t-1","name":"run_command","args":{"CommandLine":"git push --force"}}}`
	out, errOut, rc := runCLI(t, agy, "hook", "--event", "agy:PreToolUse", "--sock", sockPath, "--timeout", "500")
	var deny map[string]string
	if rc != 0 || json.Unmarshal([]byte(out), &deny) != nil || deny["decision"] != "deny" || deny["reason"] != "no force push" {
		t.Fatalf("agy run_command force push on a dead socket: rc=%d stdout=%q stderr=%q; want agy's deny", rc, out, errOut)
	}
	devin := `{"hook_event_name":"PreToolUse","session_id":"s-1","tool_name":"exec","tool_input":{"command":"git push --force"}}`
	out, errOut, rc = runCLI(t, devin, "hook", "--event", "devin:PreToolUse", "--sock", sockPath, "--timeout", "500")
	if rc != 2 || errOut != "no force push\n" {
		t.Fatalf("devin exec force push on a dead socket: rc=%d stdout=%q stderr=%q; want held", rc, out, errOut)
	}
	plain := `{"hookEventName":"PreToolUse","conversationId":"c-1","toolCall":{"id":"t-2","name":"run_command","args":{"CommandLine":"ls"}}}`
	out, errOut, rc = runCLI(t, plain, "hook", "--event", "agy:PreToolUse", "--sock", sockPath, "--timeout", "500")
	if rc == 2 || strings.Contains(out, "deny") {
		t.Fatalf("an ordinary agy shell call: rc=%d stdout=%q stderr=%q; want unheld", rc, out, errOut)
	}
}
