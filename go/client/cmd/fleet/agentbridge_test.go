package main


import (
	"encoding/hex"
	"encoding/json"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// agentBridgeHome lays out a throwaway fleet home: <fleet>/_global/fleetd-front/seats/
// with the given seat records, FLEET_HOME pointed at it.
func agentBridgeHome(t *testing.T, records map[string]map[string]any) string {
	t.Helper()
	dir := t.TempDir()
	seats := filepath.Join(dir, "fleet", "_global", "fleetd-front", "seats")
	if err := os.MkdirAll(seats, 0o700); err != nil {
		t.Fatal(err)
	}
	for name, rec := range records {
		rec["seat"] = name
		raw, err := json.Marshal(rec)
		if err != nil {
			t.Fatal(err)
		}
		if err := os.WriteFile(filepath.Join(seats, name+".json"), raw, 0o600); err != nil {
			t.Fatal(err)
		}
	}
	t.Setenv("FLEET_HOME", filepath.Join(dir, "fleet"))
	// TMPDIR must stay short: the fake fleetd binds a unix socket under it, and a
	// t.TempDir path plus the job's temp root overflows the 108-byte socket bound.
	short, err := os.MkdirTemp("/tmp", "abt")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { os.RemoveAll(short) })
	t.Setenv("TMPDIR", short)
	return dir
}

// agentSendPayload is the PostToolUse payload real Claude Code 2.1.358 gave for a name it has nobody of.
func agentSendPayload(to, message string) *agentHookPayload {
	input, _ := json.Marshal(map[string]any{"to": to, "summary": message, "message": message})
	resp, _ := json.Marshal(map[string]any{
		"success": false,
		"message": "No agent named '" + to + "' is reachable.\nUse ListAgents to see everyone you can message.",
		"display": "Not sent — no agent named '" + to + "' is reachable.",
	})
	return &agentHookPayload{HookEventName: "PostToolUse", ToolName: "SendMessage", ToolInput: input, ToolResponse: resp}
}

// agentPostFleetd is a fake fleetd that prepares row-1 and answers chat.post with `post`.
func agentPostFleetd(t *testing.T, post func() proto.Response) (string, string, func() []map[string]any) {
	t.Helper()
	agentBridgeHome(t, map[string]map[string]any{"fleet-demopc": {"project": "fleet-dev"}})
	return chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		switch op {
		case "chat.post_prepare":
			data, _ := json.Marshal(map[string]any{
				"row":      map[string]any{"id": "row-1", "verb": "dm"},
				"room":     "dm:test",
				"typed":    false,
				"sign_hex": hex.EncodeToString([]byte("arc-chat-row/1\n{\"id\":\"row-1\"}")),
				"notes":    []string{},
				"rc":       0,
				"before":   []any{},
			})
			return proto.Response{OK: true, Data: data}
		case "chat.post":
			return post()
		}
		return proto.Response{OK: false, Error: "op_not_native"}
	})
}

func agentPosted(rc int, room any, lines, notes []string) proto.Response {
	data, _ := json.Marshal(map[string]any{"lines": lines, "notes": notes, "rc": rc, "room": room, "wrote": room != nil})
	return proto.Response{OK: true, Data: data}
}

// agentAnswer reads what the bridge put in the place of the tool's output.
func agentAnswer(t *testing.T, out string) (success bool, message string) {
	t.Helper()
	var answer struct {
		HookSpecificOutput struct {
			HookEventName     string `json:"hookEventName"`
			UpdatedToolOutput struct {
				Success bool   `json:"success"`
				Message string `json:"message"`
			} `json:"updatedToolOutput"`
		} `json:"hookSpecificOutput"`
	}
	if err := json.Unmarshal([]byte(out), &answer); err != nil {
		t.Fatalf("no hook answer: %q (%v)", out, err)
	}
	if answer.HookSpecificOutput.HookEventName != "PostToolUse" {
		t.Fatalf("answer = %s", out)
	}
	return answer.HookSpecificOutput.UpdatedToolOutput.Success, answer.HookSpecificOutput.UpdatedToolOutput.Message
}

// Every call the bridge must leave alone reaches neither fleetd nor the model: one not run yet,
// which another hook may refuse; one Claude Code delivered itself to a helper of that name, or
// refused for a reason of its own; a helper's own call; a message that is no text; a stranger.
func TestAgentBridgeLeavesEveryOtherCall(t *testing.T) {
	keyPath, sock, seen := agentPostFleetd(t, func() proto.Response { return agentPosted(0, "dm:test", nil, nil) })
	cases := map[string]func(p *agentHookPayload){
		"before the call": func(p *agentHookPayload) { p.HookEventName, p.ToolResponse = "PreToolUse", nil },
		"helper has the name": func(p *agentHookPayload) {
			p.ToolResponse = json.RawMessage(`{"success":true,"message":"Message queued for delivery to fleet-demopc at its next tool round."}`)
		},
		"another refusal": func(p *agentHookPayload) {
			p.ToolResponse = json.RawMessage(`{"success":false,"message":"'fleet-demopc' now means a different agent than it did earlier in this conversation; nothing was sent."}`)
		},
		"answer unread": func(p *agentHookPayload) {
			p.ToolResponse = json.RawMessage(`"No agent named 'fleet-demopc' is reachable."`)
		},
		"a helper's own call": func(p *agentHookPayload) { p.AgentID = "ab73e7fe3490e8968" },
		"no text": func(p *agentHookPayload) {
			p.ToolInput = json.RawMessage(`{"to":"fleet-demopc","summary":"stop now","message":{"type":"shutdown_request"}}`)
		},
		"no seat":  func(p *agentHookPayload) { *p = *agentSendPayload("not-a-seat", "hi") },
		"ref form": func(p *agentHookPayload) { *p = *agentSendPayload("fleet-demopc [a1b2]", "hi") },
		"a path":   func(p *agentHookPayload) { *p = *agentSendPayload("../fleet-demopc", "hi") },
	}
	for name, change := range cases {
		p := agentSendPayload("fleet-demopc", "hello")
		change(p)
		if out := agentBridgeAnswer(p, sock, keyPath, time.Now()); out != "" {
			t.Errorf("%s: answered %s", name, out)
		}
	}
	if calls := seen(); len(calls) != 0 {
		t.Fatalf("fleetd was asked: %v", calls)
	}
}

// A name Claude Code has nobody of and Fleet has: posted as `fleet dm` would, once, and the
// answer carries the stored row's id.
func TestAgentBridgeDeliversWithItsRowID(t *testing.T) {
	keyPath, sock, seen := agentPostFleetd(t, func() proto.Response { return agentPosted(0, "dm:test", nil, nil) })
	ok, said := agentAnswer(t, agentBridgeAnswer(agentSendPayload("fleet-demopc", "hello fleet"), sock, keyPath, time.Now()))
	if !ok || !strings.Contains(said, "Delivered by Fleet to fleet-demopc (id row-1)") {
		t.Fatalf("success %v: %s", ok, said)
	}
	posts := 0
	for _, call := range seen() {
		fields, _ := call["fields"].(map[string]any)
		switch call["op"] {
		case "chat.post":
			posts++
		case "chat.post_prepare":
			args, _ := fields["args"].([]any)
			if fields["verb"] != "dm" || len(args) != 1 || args[0] != "fleet-demopc" || fields["body"] != "hello fleet" {
				t.Fatalf("prepare = %v", fields)
			}
		}
	}
	if posts != 1 {
		t.Fatalf("%d posts, want 1", posts)
	}
}

func TestAgentBridgeSaysTheWaitThatAnswersNotifyWhenIdle(t *testing.T) {
	keyPath, sock, _ := agentPostFleetd(t, func() proto.Response { return agentPosted(0, "dm:test", nil, nil) })
	asked, _ := json.Marshal(map[string]any{"to": "fleet-demopc", "summary": "hello fleet", "message": "hello fleet", "notify_when_idle": true})
	p := agentSendPayload("fleet-demopc", "hello fleet")
	p.ToolInput = asked
	ok, said := agentAnswer(t, agentBridgeAnswer(p, sock, keyPath, time.Now()))
	if !ok || !strings.Contains(said, "`fleet chat wait --idle fleet-demopc`") {
		t.Fatalf("success %v: %s", ok, said)
	}
	if strings.Contains(said, "not something Fleet can do yet") {
		t.Fatalf("the wait is here: %s", said)
	}
	// Without the flag nothing about a wait is said.
	ok, said = agentAnswer(t, agentBridgeAnswer(agentSendPayload("fleet-demopc", "hello fleet"), sock, keyPath, time.Now()))
	if !ok || strings.Contains(said, "chat wait") {
		t.Fatalf("success %v: %s", ok, said)
	}
}

// What is not delivered is never called so: fleetd's refusal says it was not sent; an outcome
// nobody knows says so with the id to look by, and never "not sent" (a second send would arrive
// twice); a row stored for a reader that is down, or still on its way, says that.
func TestAgentBridgeSaysWhatBecameOfTheMessage(t *testing.T) {
	was := agentPostWithin
	agentPostWithin = time.Second
	t.Cleanup(func() { agentPostWithin = was })
	const unknown = "not known whether it arrived, id row-1. Look with `fleet chat read --id row-1`"
	for name, c := range map[string]struct {
		post func() proto.Response
		want string
		ok   bool
	}{
		"refused":         {func() proto.Response { return agentPosted(2, nil, nil, []string{"the room is closed"}) }, "the room is closed. The message was not sent.", false},
		"refused by code": {func() proto.Response { return proto.Response{OK: false, Error: "session_busy"} }, "The message was not sent.", false},
		"no answer in time": {func() proto.Response { time.Sleep(1500 * time.Millisecond); return agentPosted(0, "dm:test", nil, nil) },
			unknown, false},
		"deadline":        {func() proto.Response { return proto.Response{OK: false, Error: "handler_deadline"} }, unknown, false},
		"outcome unknown": {func() proto.Response { return proto.Response{OK: false, Error: "backend_outcome_unknown"} }, unknown, false},
		"empty answer":    {func() proto.Response { return proto.Response{OK: true, Data: json.RawMessage(`{}`)} }, unknown, false},
		"reader down":     {func() proto.Response { return agentPosted(1, "dm:test", nil, []string{"fleet-demopc is not running"}) }, "has not reached it yet: fleet-demopc is not running. Do not send it again", true},
		"on its way": {func() proto.Response {
			return agentPosted(0, "dm:test", []string{"fleet chat: NOT DELIVERED YET to @fleet-demopc: the writer was not reached"}, nil)
		}, "has not reached it yet", true},
	} {
		t.Run(name, func(t *testing.T) {
			keyPath, sock, _ := agentPostFleetd(t, c.post)
			ok, said := agentAnswer(t, agentBridgeAnswer(agentSendPayload("fleet-demopc", "hello"), sock, keyPath, time.Now()))
			if ok != c.ok || !strings.Contains(said, c.want) || strings.Contains(said, "Delivered by Fleet") {
				t.Fatalf("success %v: %s", ok, said)
			}
			if c.want == unknown && strings.Contains(said, "was not sent") {
				t.Fatalf("an unknown outcome reads as not sent: %s", said)
			}
		})
	}
}

// ListAgents grows by Fleet's agents — the sender's own project first — and keeps the
// original listing whole.
func TestAgentBridgeListAgentsAppendsFleetAgents(t *testing.T) {
	agentBridgeHome(t, map[string]map[string]any{
		"me":          {"project": "fleet-dev"},
		"fleet-demopc":  {"project": "fleet-dev"},
		"other-agent": {"project": "other-proj"},
		"helper-x":    {"project": "fleet-dev"},
		"gone-one":    {"project": "fleet-dev"},
		"crashed-one": {"project": "fleet-dev"},
		"far-one":     {"project": "fleet-dev"},
		"paused-one":  {"project": "fleet-dev"},
		"windowless":  {"project": "fleet-dev"},
	})
	t.Setenv("FLEET_CHAT_NAME", "me")
	roster, _ := json.Marshal(map[string]any{"seats": []map[string]any{
		{"seat": "me", "program": "claude", "state": "Working"},
		{"seat": "fleet-demopc", "program": "agy", "state": "Working"},
		{"seat": "helper-x", "program": "codex", "state": "Idle"},
		{"seat": "gone-one", "program": "qwen", "state": "Gone", "pane_host": "orca"},
		{"seat": "crashed-one", "program": "qwen", "state": "Crashed", "pane_host": "orca"},
		{"seat": "far-one", "program": "codex", "state": "On another computer"},
		{"seat": "paused-one", "program": "codex", "state": "Paused"},
		{"seat": "windowless", "program": "codex", "state": "Gone", "pane_host": "headless"},
		{"seat": "other-agent", "program": "codex", "state": "Asleep"},
	}})
	keyPath, sock, _ := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		if op != "cli.run" {
			return proto.Response{OK: false, Error: "op_not_native"}
		}
		data, _ := json.Marshal(map[string]any{"lines": []string{string(roster)}, "notes": []string{}, "rc": 0})
		return proto.Response{OK: true, Data: data}
	})
	listing := "This session is me [abc123].\n  helper-x  ·  Claude  ·  idle"
	toolResponse, _ := json.Marshal(map[string]any{"listing": listing, "sections": []any{}, "notes": []any{}})
	p := &agentHookPayload{
		HookEventName: "PostToolUse",
		ToolName:      "ListAgents",
		ToolResponse:  toolResponse,
	}
	out := agentBridgeAnswer(p, sock, keyPath, time.Now())
	var answer struct {
		HookSpecificOutput struct {
			UpdatedToolOutput map[string]any `json:"updatedToolOutput"`
		} `json:"hookSpecificOutput"`
	}
	if err := json.Unmarshal([]byte(out), &answer); err != nil {
		t.Fatalf("no hook answer: %q (%v)", out, err)
	}
	got, _ := answer.HookSpecificOutput.UpdatedToolOutput["listing"].(string)
	if !strings.HasPrefix(got, listing) {
		t.Fatalf("the original listing was not kept whole:\n%s", got)
	}
	if !strings.Contains(got, fleetListingMark) {
		t.Fatalf("no Fleet section:\n%s", got)
	}
	neon := strings.Index(got, "fleet-demopc")
	other := strings.Index(got, "other-agent")
	if neon < 0 || other < 0 || neon > other {
		t.Fatalf("the sender's project does not come first:\n%s", got)
	}
	if strings.Count(got, "helper-x") != 1 {
		t.Fatalf("a name Claude Code lists itself is offered as Fleet's too:\n%s", got)
	}
	if strings.Contains(got, "\n  me  ") {
		t.Fatalf("the sender listed itself:\n%s", got)
	}
	section := got[strings.Index(got, fleetListingMark):]
	if lines := strings.Count(section, "\n") + 1; lines > 40 {
		t.Fatalf("the section is %d lines, over 40:\n%s", lines, section)
	}
	// Fleet's own state, one word each; a seat `fleet chat dm` calls down is offered no message and stands last.
	for _, row := range []string{
		"fleet-demopc  ·  agy  ·  working  ·  message it with SendMessage",
		"other-agent  ·  codex  ·  asleep  ·  message it with SendMessage",
		"far-one  ·  codex  ·  on-another-computer  ·  message it with SendMessage",
		"paused-one  ·  codex  ·  paused  ·  message it with SendMessage",
		"windowless  ·  codex  ·  gone  ·  message it with SendMessage",
		"gone-one  ·  qwen  ·  gone  ·  no message reaches it now",
		"crashed-one  ·  qwen  ·  crashed  ·  no message reaches it now",
	} {
		if !strings.Contains(got, "\n  "+row+"\n") && !strings.HasSuffix(got, "\n  "+row) {
			t.Errorf("no row %q:\n%s", row, got)
		}
	}
	if strings.Index(got, "gone-one") < other {
		t.Errorf("a seat that is down stands before one that reads:\n%s", got)
	}
}

// An agreement fleetd is slow to hear does not hold the answer until Claude Code cuts the hook off: the message reads as
// sent, its agreement as not known.
func TestAgentBridgeAnswersWhileAnAgreementIsSlowToBeHeard(t *testing.T) {
	was := agentHearWithin
	agentHearWithin = time.Second
	t.Cleanup(func() { agentHearWithin = was })
	t.Setenv("FABD_PROJECT", "")
	t.Setenv("FABD_REPO", "")
	t.Setenv("FABD_CLIENT_ROOT", "")
	agentBridgeHome(t, map[string]map[string]any{"fleet-demopc": {"project": "fleet-dev"}})
	repo := t.TempDir()
	gitIn(t, repo, "init", "-q", "-b", "main")
	gitIn(t, repo, "commit", "-q", "--allow-empty", "-m", "one")
	tip := gitIn(t, repo, "rev-parse", "HEAD")
	inDir(t, repo)
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		data := map[string]any{"room": "dm-test", "notes": []string{}, "rc": 0}
		switch op {
		case "chat.post_prepare":
			data["row"], data["sign_hex"] = map[string]any{"id": "row-1"}, hex.EncodeToString([]byte("arc-chat-row/1\n{}"))
		case "chat.post":
			data["block"] = map[string]any{"room": "dm-test", "tip": tip, "block": "AGREED " + tip, "key": "block:me:row-1"}
		case "meld.block":
			time.Sleep(1500 * time.Millisecond)
		}
		raw, _ := json.Marshal(data)
		return proto.Response{OK: true, Data: raw}
	})
	ok, said := agentAnswer(t, agentBridgeAnswer(agentSendPayload("fleet-demopc", "AGREED "+tip), sock, keyPath, time.Now()))
	if !ok || !strings.Contains(said, "(id row-1)") || !strings.Contains(said, "did not say in time") {
		t.Fatalf("success %v: %s", ok, said)
	}
	time.Sleep(time.Second)
	if calls := seen(); calls[len(calls)-1]["op"] != "meld.block" {
		t.Fatalf("fleetd was not told: %v", calls)
	}
}
