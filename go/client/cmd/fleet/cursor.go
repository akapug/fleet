package main

// A Cursor seat runs fleetc under Cursor's own event names and payload shape (fleetd/hooks/cursor.py). fleetd maps them at
// its intake; on a NO ANSWER the client has to do the same before it checks the always-hold denials, or a hold keyed on
// "PreToolUse" never matches Cursor's "preToolUse" and a Cursor call runs where a Claude call is refused. The tables are
// fleetd/hooks/cursor.py's EVENTS and TOOLS, kept equal by tests/fleetd/test_cursor_hooks.py.

import (
	"encoding/json"
	"fmt"
	"os"
	"strings"
)

// cursorEvents is fleetd/hooks/cursor.py's EVENTS: Cursor's event name -> the fleet event it means.
var cursorEvents = map[string]string{
	"preToolUse":         "PreToolUse",
	"postToolUse":        "PostToolUse",
	"beforeSubmitPrompt": "UserPromptSubmit",
	"stop":               "Stop",
	"preCompact":         "PreCompact",
	"sessionStart":       "SessionStart",
	"sessionEnd":         "SessionEnd",
	"subagentStop":       "SubagentStop",
}

// cursorTools is fleetd/hooks/cursor.py's TOOLS: Cursor's tool name -> the name the holds read. Absent is the same in both.
var cursorTools = map[string]string{
	"Shell": "Bash",
}

// agyTools and devinTools are fleetd/hooks/agy.py's and devin.py's TOOLS: the CLI's shell tool -> the name the holds read.
var agyTools = map[string]string{"run_command": "Bash"}
var devinTools = map[string]string{"exec": "Bash"}

// asVendorCall is the event and payload a hold reads for an agy or Devin seat's call, whose hook line names its event
// "agy:<Event>" / "devin:<Event>" (fleetd/seathooks.py): agy's toolCall {name, args.CommandLine} becomes tool_name and
// tool_input.command as agy.request shapes it, and Devin's exec tool is Bash. ok is false for any other event.
func asVendorCall(event string, payload []byte) (string, []byte, bool) {
	var prefix string
	switch {
	case strings.HasPrefix(event, "agy:"):
		prefix = "agy:"
	case strings.HasPrefix(event, "devin:"):
		prefix = "devin:"
	default:
		return event, payload, false
	}
	fleet := strings.TrimPrefix(event, prefix)
	var call map[string]any
	if json.Unmarshal(payload, &call) != nil || call == nil {
		return fleet, payload, true
	}
	call["hook_event_name"] = fleet
	if prefix == "agy:" {
		if tc, ok := call["toolCall"].(map[string]any); ok {
			name, _ := tc["name"].(string)
			if mapped, ok := agyTools[name]; ok {
				name = mapped
			}
			input := map[string]any{}
			if args, ok := tc["args"].(map[string]any); ok {
				for k, v := range args {
					input[k] = v
				}
				if line, ok := args["CommandLine"].(string); ok {
					input["command"] = line
				}
			}
			call["tool_name"], call["tool_input"] = name, input
		}
	} else if tool, ok := call["tool_name"].(string); ok {
		if mapped, ok := devinTools[tool]; ok {
			call["tool_name"] = mapped
		}
	}
	out, err := json.Marshal(call)
	if err != nil {
		return fleet, payload, true
	}
	return fleet, out, true
}

// asFleetCall is the event and payload a hold reads for this call: a Cursor-named event comes back as the fleet event it
// means, its tool name mapped and a JSON-string tool_input decoded, as cursor.request shapes it; an agy or Devin event as
// asVendorCall shapes it; any other call is as given.
func asFleetCall(event string, payload []byte) (string, []byte) {
	if fleet, out, ok := asVendorCall(event, payload); ok {
		return fleet, out
	}
	fleet, ok := cursorEvents[event]
	if !ok {
		return event, payload
	}
	var call map[string]any
	if json.Unmarshal(payload, &call) != nil || call == nil {
		return fleet, payload
	}
	call["hook_event_name"] = fleet
	if tool, ok := call["tool_name"].(string); ok {
		if mapped, ok := cursorTools[tool]; ok {
			call["tool_name"] = mapped
		}
	}
	if given, ok := call["tool_input"].(string); ok {
		var decoded map[string]any
		if json.Unmarshal([]byte(given), &decoded) == nil {
			call["tool_input"] = decoded
		}
	}
	out, err := json.Marshal(call)
	if err != nil {
		return fleet, payload
	}
	return fleet, out
}

// claudeHarness is judge.harness() == "claude": FLEET_AGENT_HARNESS when set, else a Claude Code process's own marks.
func claudeHarness() bool {
	if named := strings.ToLower(strings.TrimSpace(os.Getenv("FLEET_AGENT_HARNESS"))); named != "" {
		return named == "claude"
	}
	return os.Getenv("CLAUDE_CODE_SESSION_ID") != "" || os.Getenv("CLAUDECODE") != ""
}

// refuse is the exit 2 a held or blocked miss makes, why on stderr. A Cursor event also gets the answer fleetd's own
// cursor.answer gives a refusal on it (permission deny with user/agent_message on preToolUse, a followup_message on stop),
// so the call is refused whichever channel Cursor reads.
func refuse(event, why string) {
	// A Claude Code PreToolUse refusal is its JSON deny decision, exit 0: there exit 2 reads as "hook error: [<this whole hook
	// command>]: <why>", the reason behind about 900 characters of shell that a code-mode summary cuts off (meta 12-02). The
	// front answers its own refusals the same way (judge.refusal); fleetd is down on this path, so the harness is read here.
	if event == "PreToolUse" && claudeHarness() {
		answer, _ := json.Marshal(map[string]map[string]string{"hookSpecificOutput": {
			"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": strings.TrimSpace(why)}})
		fmt.Println(string(answer))
		os.Exit(0)
	}
	// agy reads a failed hook as a deny already; its own shape says why in the agent's words, with exit 0 (fleetd/hooks/agy.py).
	switch event {
	case "agy:PreToolUse":
		answer, _ := json.Marshal(map[string]string{"decision": "deny", "reason": strings.TrimSpace(why)})
		fmt.Println(string(answer))
		os.Exit(0)
	case "agy:Stop":
		answer, _ := json.Marshal(map[string]string{"decision": "continue", "reason": strings.TrimSpace(why)})
		fmt.Println(string(answer))
		os.Exit(0)
	}
	switch cursorEvents[event] {
	case "PreToolUse":
		answer, _ := json.Marshal(map[string]string{"permission": "deny", "user_message": strings.TrimSpace(why), "agent_message": strings.TrimSpace(why)})
		fmt.Println(string(answer))
	case "Stop":
		answer, _ := json.Marshal(map[string]string{"followup_message": strings.TrimSpace(why)})
		fmt.Println(string(answer))
	}
	fmt.Fprint(os.Stderr, why)
	os.Exit(2)
}
