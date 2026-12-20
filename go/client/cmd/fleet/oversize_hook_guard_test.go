package main

import (
	"bytes"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestOversizeHookProtoWriteBodyRejectsPastMaxFrame(t *testing.T) {
	var emptyBuf bytes.Buffer
	if err := proto.WriteBody(&emptyBuf, nil); err == nil || emptyBuf.Len() != 0 {
		t.Fatalf("WriteBody(empty): err=%v wrote=%d; want error and 0 bytes", err, emptyBuf.Len())
	}
	var overBuf bytes.Buffer
	over := make([]byte, proto.MaxFrameBytes+1)
	if err := proto.WriteBody(&overBuf, over); err == nil || overBuf.Len() != 0 {
		t.Fatalf("WriteBody(>MaxFrameBytes): err=%v wrote=%d; want error and 0 bytes", err, overBuf.Len())
	}
	var frameBuf bytes.Buffer
	err := proto.WriteFrame(&frameBuf, map[string]string{"pad": strings.Repeat("a", proto.MaxFrameBytes)})
	if err == nil || frameBuf.Len() != 0 {
		t.Fatalf("WriteFrame(>MaxFrameBytes): err=%v wrote=%d; want error and 0 bytes", err, frameBuf.Len())
	}
}

// TestOversizeHookRefusesAgyAndMalformedPastFrame checks that an oversize agy:PreToolUse
// (Gemini write_file / run_command past 16 MiB) and an oversize malformed/truncated PreToolUse
// payload are both refused with their reason and never run unanswered, while ordinary agy calls pass.
func TestOversizeHookRefusesAgyAndMalformedPastFrame(t *testing.T) {
	big := strings.Repeat("x", proto.MaxFrameBytes+1024)

	t.Run("agy-pretooluse-oversize-refused", func(t *testing.T) {
		state, primary := frameState(t)
		stdin, _ := json.Marshal(map[string]any{
			"conversationId": "conv-x",
			"toolCall": map[string]any{
				"id":   "call-big",
				"name": "write_file",
				"args": map[string]any{"Path": "/work/big.txt", "Content": big},
			},
		})
		got := frameFront(t, primary, "", proto.MaxFrameBytes, frameVerdict())
		out, stderr, rc := runCLIEnv(t, []string{"FLEET_HOOK_RESTART_WAIT_MS=0"}, string(stdin),
			"hook", "--event", "agy:PreToolUse", "--sock", primary, "--timeout", "20000", "--hello", "5000")
		notSent(t, got, "agy:PreToolUse", rc, stderr)
		var doc map[string]string
		if rc != 0 || json.Unmarshal([]byte(strings.TrimSpace(out)), &doc) != nil ||
			doc["decision"] != "deny" || !strings.Contains(doc["reason"], "[fleetc] BLOCKED:") {
			t.Fatalf("oversize agy:PreToolUse must return agy JSON deny: rc=%d stdout=%q stderr=%q", rc, out, stderr)
		}
		onePayloadTooLarge(t, state, "agy:PreToolUse")
	})

	t.Run("malformed-json-oversize-refused", func(t *testing.T) {
		state, primary := frameState(t)
		// Truncated invalid JSON larger than MaxFrameBytes must refuse, never fall into transport_failed exit 0.
		stdin := `{"hook_event_name":"PreToolUse","tool_name":"Write","tool_input":{"content":"` + big
		got := frameFront(t, primary, "", proto.MaxFrameBytes, frameVerdict())
		out, stderr, rc := runCLIEnv(t, []string{"FLEET_HOOK_RESTART_WAIT_MS=0"}, stdin,
			"hook", "--event", "PreToolUse", "--sock", primary, "--timeout", "20000", "--hello", "5000")
		notSent(t, got, "PreToolUse", rc, stderr)
		if rc != 2 || out != "" || !strings.Contains(stderr, "[fleetc] BLOCKED:") {
			t.Fatalf("oversize truncated PreToolUse must refuse: rc=%d stdout=%q stderr=%q", rc, out, stderr)
		}
		onePayloadTooLarge(t, state, "PreToolUse")
	})

	t.Run("ordinary-agy-call-passes", func(t *testing.T) {
		_, primary := frameState(t)
		stdin := `{"conversationId":"conv-x","toolCall":{"id":"call-ok","name":"run_command","args":{"CommandLine":"git status"}}}`
		reply := proto.Response{OK: true, Action: `{"decision":"ask"}`}
		got := frameFront(t, primary, "", proto.MaxFrameBytes, reply)
		out, stderr, rc := runCLIEnv(t, []string{"FLEET_HOOK_RESTART_WAIT_MS=0"}, stdin,
			"hook", "--event", "agy:PreToolUse", "--sock", primary, "--timeout", "20000", "--hello", "5000")
		call := <-got
		if call.err != nil || call.req == nil {
			t.Fatalf("ordinary agy call must reach the front: err=%v sent=%t", call.err, call.req != nil)
		}
		if rc != 0 || strings.TrimSpace(out) != `{"decision":"ask"}` || stderr != "" {
			t.Fatalf("ordinary agy call: rc=%d stdout=%q stderr=%q", rc, out, stderr)
		}
	})
}

// TestOversizeHookRefusesPastMaxFrameWhenFrontDown verifies that an oversize (>16 MiB)
// decision-bearing hook call is still refused when no front answers the dial (dial_failed).
func TestOversizeHookRefusesPastMaxFrameWhenFrontDown(t *testing.T) {
	big := strings.Repeat("y", proto.MaxFrameBytes+1024)

	t.Run("claude-pretooluse-front-down", func(t *testing.T) {
		state, primary := frameState(t)
		stdin, _ := json.Marshal(map[string]any{
			"hook_event_name": "PreToolUse",
			"tool_name":       "Write",
			"tool_input":      map[string]any{"file_path": "/work/x", "content": big},
		})
		out, stderr, rc := runCLIEnv(t, []string{"FLEET_HOOK_RESTART_WAIT_MS=0"}, string(stdin),
			"hook", "--sock", primary, "--timeout", "500", "--hello", "200")
		if rc != 2 || out != "" || !strings.Contains(stderr, "[fleetc] BLOCKED:") {
			t.Fatalf("oversize PreToolUse on dead front must refuse: rc=%d stdout=%q stderr=%q", rc, out, stderr)
		}
		onePayloadTooLarge(t, state, "PreToolUse")
	})

	t.Run("agy-pretooluse-front-down", func(t *testing.T) {
		state, primary := frameState(t)
		stdin, _ := json.Marshal(map[string]any{
			"conversationId": "conv-x",
			"toolCall": map[string]any{
				"id":   "call-down",
				"name": "run_command",
				"args": map[string]any{"CommandLine": big},
			},
		})
		out, stderr, rc := runCLIEnv(t, []string{"FLEET_HOOK_RESTART_WAIT_MS=0"}, string(stdin),
			"hook", "--event", "agy:PreToolUse", "--sock", primary, "--timeout", "500", "--hello", "200")
		var doc map[string]string
		if rc != 0 || json.Unmarshal([]byte(strings.TrimSpace(out)), &doc) != nil ||
			doc["decision"] != "deny" || !strings.Contains(doc["reason"], "[fleetc] BLOCKED:") {
			t.Fatalf("oversize agy:PreToolUse on dead front must return agy JSON deny: rc=%d stdout=%q stderr=%q", rc, out, stderr)
		}
		onePayloadTooLarge(t, state, "agy:PreToolUse")
	})
}

// TestAgyInvokeSubagentMatchesOfflineNestedSpawnHold verifies that agyTools maps
// invoke_subagent to Agent so offline always-hold denials catch nested Gemini spawns.
func TestAgyInvokeSubagentMatchesOfflineNestedSpawnHold(t *testing.T) {
	state, primary := frameState(t)
	holdsDoc := `{"format":"` + holdsFormat + `","holds":[{"name":"nested-spawn","event":"PreToolUse","stderr":"[fleet argv-guard] BLOCKED: nested spawn\n","when":[{"field":"agent_id","nonblank":true},{"field":"tool_name","in":["Agent","Task","Workflow"]}]}]}`
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(holdsDoc), 0o600); err != nil {
		t.Fatal(err)
	}
	payload := []byte(`{"conversationId":"conv-x","agent_id":"sub-1","toolCall":{"id":"call-1","name":"invoke_subagent","args":{"TypeName":"self","Role":"Worker","Prompt":"Run"}}}`)
	held, note, corrupt := heldOnMiss(primary, "agy:PreToolUse", payload)
	if corrupt || note != "" || held == nil || held.Name != "nested-spawn" {
		t.Fatalf("invoke_subagent must match nested-spawn hold: held=%v note=%q corrupt=%v", held, note, corrupt)
	}
}
