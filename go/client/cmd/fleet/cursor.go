package main


import (
	"encoding/json"
	"fmt"
	"os"
	"strings"
)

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

var cursorTools = map[string]string{
	"Shell": "Bash",
}

var agyTools = map[string]string{"run_command": "Bash", "invoke_subagent": "Agent", "send_message": "SendMessage"}
var devinTools = map[string]string{"exec": "Bash"}
var opencodeTools = map[string]string{"shell": "Bash", "bash": "Bash"}

// asVendorCall is the event and payload a hold reads for an agy, Devin or OpenCode seat's call, whose hook line names its
// event "agy:<Event>" / "devin:<Event>" / "opencode:<Event>" (fleetd-seats seathooks.rs): agy's toolCall {name, args.CommandLine} becomes tool_name and
// tool_input.command as agy.request shapes it, and Devin's exec and OpenCode's shell are Bash. ok is false for any other event.
func asVendorCall(event string, payload []byte) (string, []byte, bool) {
	var prefix string
	tools := devinTools
	switch {
	case strings.HasPrefix(event, "agy:"):
		prefix = "agy:"
	case strings.HasPrefix(event, "devin:"):
		prefix = "devin:"
	case strings.HasPrefix(event, "opencode:"):
		prefix, tools = "opencode:", opencodeTools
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
		if mapped, ok := tools[tool]; ok {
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
// means, its tool name mapped and a JSON-string tool_input decoded, as cursor.request shapes it; an agy, Devin or OpenCode event as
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

func agyNeutral(event string) (answer string, ok bool) {
	switch {
	case event == "agy:PreToolUse":
		return `{"decision": "ask"}`, true
	case event == "agy:Stop":
		return `{"decision": ""}`, true
	case strings.HasPrefix(event, "agy:"):
		return "{}", true
	}
	return "", false
}

// exitMiss ends a call that got no answer: the non-blocking exit 1, except on an agy event, which reads any
// nonzero exit as a deny: there it is the event's neutral answer and exit 0.
func exitMiss(event string) {
	if answer, ok := agyNeutral(event); ok {
		fmt.Println(answer)
		os.Exit(0)
	}
	os.Exit(1)
}

// refuse is the exit 2 a held or blocked miss makes, why on stderr. A Cursor event also gets the answer fleetd's own
// cursor.answer gives a refusal on it (permission deny with user/agent_message on preToolUse, a followup_message on stop),
// so the call is refused whichever channel Cursor reads.
func refuse(event, why string) {
	// A Claude Code PreToolUse refusal is its JSON deny decision, exit 0: there exit 2 reads as "hook error: [<this
	// whole hook command>]: <why>", the reason behind about 900 characters of shell that a code-mode summary cuts off.
	// The front answers its own refusals the same way (judge.refusal); fleetd is down on this path, so the harness is
	// read here.
	if event == "PreToolUse" && claudeHarness() {
		answer, _ := json.Marshal(map[string]map[string]string{"hookSpecificOutput": {
			"hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": strings.TrimSpace(why)}})
		fmt.Println(string(answer))
		os.Exit(0)
	}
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
