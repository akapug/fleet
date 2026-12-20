package main

import (
	"bytes"
	"crypto/sha256"
	"encoding/binary"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"

	"github.com/akapug/fleet/client/internal/proto"
)

// frameFront is one front connection that reads the hook under limit as fleetd-front wire.rs does (refused on the
// 4-byte prefix, the body never read), and answers reply. Its result is the request it read, or nil when the client
// sent none, or the error.
type frameCall struct {
	req  map[string]json.RawMessage
	size int // the request body's length on the wire
	err  error
}

func frameFront(t *testing.T, path, ackExtra string, limit int, reply proto.Response) <-chan frameCall {
	t.Helper()
	ln, err := net.ListenUnix("unix", &net.UnixAddr{Name: path, Net: "unix"})
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = ln.Close() })
	done := make(chan frameCall, 1)
	go func() {
		_ = ln.SetDeadline(time.Now().Add(30 * time.Second))
		conn, err := ln.AcceptUnix()
		if err != nil {
			done <- frameCall{err: err}
			return
		}
		defer conn.Close()
		_ = conn.SetDeadline(time.Now().Add(30 * time.Second))
		var hello map[string]any
		if err := proto.ReadFrame(conn, &hello); err != nil {
			done <- frameCall{err: err}
			return
		}
		if err := proto.WriteFrame(conn, json.RawMessage(`{"ok":true,"proto":1,"server":"fixture","min_proto":1,"max_proto":1`+ackExtra+`}`)); err != nil {
			done <- frameCall{err: err}
			return
		}
		var head [4]byte
		if _, err := io.ReadFull(conn, head[:]); err != nil {
			if errors.Is(err, io.EOF) {
				done <- frameCall{} // the client sent no request
				return
			}
			done <- frameCall{err: err}
			return
		}
		n := binary.BigEndian.Uint32(head[:])
		if n == 0 || int(n) > limit {
			done <- frameCall{err: fmt.Errorf("invalid_frame_length %d (the front reads %d)", n, limit)}
			return
		}
		body := make([]byte, n)
		if _, err := io.ReadFull(conn, body); err != nil {
			done <- frameCall{err: err}
			return
		}
		var req map[string]json.RawMessage
		if err := json.Unmarshal(body, &req); err != nil {
			done <- frameCall{err: err}
			return
		}
		done <- frameCall{req: req, size: int(n), err: proto.WriteFrame(conn, reply)}
	}()
	return done
}

func frameState(t *testing.T) (state, primary string) {
	t.Helper()
	state, err := os.MkdirTemp("", "fc-")
	if err != nil {
		t.Fatal(err)
	}
	t.Cleanup(func() { _ = os.RemoveAll(state) })
	primary = filepath.Join(state, "run", "fleetd.sock")
	if err := os.MkdirAll(filepath.Dir(primary), 0o700); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(state, holdsFile), []byte(`{"format":"`+holdsFormat+`","holds":[]}`), 0o600); err != nil {
		t.Fatal(err)
	}
	return state, primary
}

func frameVerdict() proto.Response {
	exit := 2
	return proto.Response{OK: true, Exit: &exit, Stderr: "fixture verdict ran\n"}
}

func runFramedHook(t *testing.T, primary string, stdin []byte) (string, string, int) {
	t.Helper()
	return runCLIEnv(t, []string{"FLEET_HOOK_RESTART_WAIT_MS=0"}, string(stdin),
		"hook", "--sock", primary, "--timeout", "20000", "--hello", "5000")
}

// notSent checks the client wrote no hook request: the fixture front saw a hello and then the connection's end.
func notSent(t *testing.T, got <-chan frameCall, event string, rc int, stderr string) {
	t.Helper()
	if call := <-got; call.err != nil || call.req != nil {
		t.Fatalf("an oversize %s must write nothing: fixture err=%v, request sent=%t (client rc=%d stderr=%q)",
			event, call.err, call.req != nil, rc, stderr)
	}
}

// answeredCapped checks a PostToolUse whose tool_response was over the head went out as head, bytes and sha256,
// and the front's verdict came back.
func answeredCapped(t *testing.T, got <-chan frameCall, stdin []byte, rc int, stderr string) {
	t.Helper()
	if rc != 2 || stderr != "fixture verdict ran\n" {
		t.Fatalf("the hook was not answered: rc=%d stderr=%q", rc, stderr)
	}
	call := <-got
	if call.err != nil || call.req == nil {
		t.Fatalf("the capped request was not sent: err=%v sent=%t", call.err, call.req != nil)
	}
	var sent, orig map[string]json.RawMessage
	if err := json.Unmarshal(call.req["payload"], &sent); err != nil {
		t.Fatal(err)
	}
	if err := json.Unmarshal(stdin, &orig); err != nil {
		t.Fatal(err)
	}
	sum := sha256.Sum256(orig["tool_response"])
	var tr struct {
		Head  string `json:"head"`
		Bytes int    `json:"bytes"`
		SHA   string `json:"sha256"`
	}
	if err := json.Unmarshal(sent["tool_response"], &tr); err != nil {
		t.Fatalf("tool_response: %v (%s)", err, sent["tool_response"])
	}
	if tr.Bytes != len(orig["tool_response"]) || tr.SHA != hex.EncodeToString(sum[:]) || len(tr.Head) == 0 || len(tr.Head) > defaultToolResponseHead {
		t.Fatalf("capped tool_response = %+v, want bytes %d", tr, len(orig["tool_response"]))
	}
}

func onePayloadTooLarge(t *testing.T, state, event string) {
	t.Helper()
	rows := counterRows(t, state)
	if len(rows) != 1 || rows[0]["why"] != "payload_too_large" || rows[0]["event"] != event {
		t.Fatalf("want one payload_too_large %s row, got %v", event, rows)
	}
}

// A 40 MB Read's PostToolUse is answered. The whole tool_response is not the frame: the client sends its head,
// its byte count and its sha256 (hooks.tool_response_head_bytes, default 4096), which the front can read.
func TestCurrentHookFrameCapFortyMegabyteReadIsAnswered(t *testing.T) {
	_, primary := frameState(t)
	stdin, _ := json.Marshal(map[string]any{
		"hook_event_name": "PostToolUse", "session_id": "fc-1", "tool_name": "Read",
		"tool_response": map[string]any{"stdout": strings.Repeat("y", 40<<20), "stderr": "", "interrupted": false},
	})
	got := frameFront(t, primary, "", proto.MaxFrameBytes, frameVerdict())
	_, stderr, rc := runFramedHook(t, primary, stdin)
	answeredCapped(t, got, stdin, rc, stderr)
}

// A front whose fleetd.max_frame_bytes is below the raw tool_response still gets the capped field, which fits.
func TestCurrentHookFrameCapHonoursTheFrontsLowerSetting(t *testing.T) {
	state, primary := frameState(t)
	const limit = 64 << 10
	stdin, _ := json.Marshal(map[string]any{
		"hook_event_name": "PostToolUse", "session_id": "fc-2", "tool_name": "Bash",
		"tool_response": map[string]any{"stdout": strings.Repeat("y", 1<<20)},
	})
	got := frameFront(t, primary, fmt.Sprintf(`,"max_frame_bytes":%d`, limit), limit, frameVerdict())
	_, stderr, rc := runFramedHook(t, primary, stdin)
	answeredCapped(t, got, stdin, rc, stderr)
	if _, err := os.Stat(filepath.Join(state, "hooks-unanswered.jsonl")); !os.IsNotExist(err) {
		t.Fatalf("a capped PostToolUse is answered, not counted: %v", err)
	}
}

// An oversize decision-bearing call is refused, never cut and never passed: nothing is written.
func TestCurrentHookFrameCapRefusesOversizeDecisionEvents(t *testing.T) {
	big := strings.Repeat("rm -rf / # ", (20<<20)/11)
	for _, tc := range []struct {
		name    string
		payload map[string]any
	}{
		{"pretooluse-tool-input", map[string]any{"hook_event_name": "PreToolUse", "session_id": "fc-3", "tool_name": "Write",
			"tool_input": map[string]any{"file_path": "/x", "content": big}}},
		{"userpromptsubmit-prompt", map[string]any{"hook_event_name": "UserPromptSubmit", "session_id": "fc-4", "prompt": big}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			state, primary := frameState(t)
			stdin, _ := json.Marshal(tc.payload)
			event := tc.payload["hook_event_name"].(string)
			got := frameFront(t, primary, "", proto.MaxFrameBytes, frameVerdict())
			out, stderr, rc := runFramedHook(t, primary, stdin)
			notSent(t, got, event, rc, stderr)
			if rc != 2 || out != "" || !strings.HasPrefix(stderr, "[fleetc] BLOCKED: this "+event+" call's request ") {
				t.Fatalf("an oversize %s must be refused, never passed: rc=%d stdout=%q stderr=%q", event, rc, out, stderr)
			}
			onePayloadTooLarge(t, state, event)
		})
	}
}

// wireSize is the request body the client writes for payload: json.Marshal of the hook request, unsigned as in these
// fixtures, with the 32-hex attempt id every call carries.
func wireSize(t *testing.T, event string, payload []byte) int {
	t.Helper()
	body, err := json.Marshal(proto.Request{Op: "hook", Event: event, Payload: payload,
		Fields: map[string]any{"attempt": strings.Repeat("0", 32)}})
	if err != nil {
		t.Fatal(err)
	}
	return len(body)
}

// escapy is text json.Marshal writes longer than it reads: '<', '>' and '&' become \u003c-style escapes (1 byte to
// 6), U+2028 becomes \u2028 (3 to 6); an escaped control character and an invalid UTF-8 byte ride along.
const escapy = "<script>a && b</script>\u2028\\t\\u0001\xff"

// handPayload writes the payload as a harness does, the escapable bytes raw (json.Marshal would pre-escape them).
func handPayload(event, key, text string) []byte {
	return []byte(`{"hook_event_name":"` + event + `","session_id":"fc-w","tool_name":"Write","tool_input":{"file_path":"/x","` + key + `":"` + text + `"}}`)
}

// The size that decides is the request on the wire, as json.Marshal writes it. A decision-bearing call whose
// request is exactly the front's bound goes out whole; one byte more is refused before anything is written.
func TestCurrentHookFrameCapExactWireBoundary(t *testing.T) {
	const limit = 64 << 10
	heavy := strings.Repeat(escapy, 600)
	base := wireSize(t, "PreToolUse", handPayload("PreToolUse", "content", heavy))
	if raw := len(handPayload("PreToolUse", "content", heavy)); base-raw < 4<<10 {
		t.Fatalf("fixture: escapes add only %d bytes; they must pass any reserve", base-raw)
	}
	for _, tc := range []struct {
		name string
		over int
	}{{"exactly-the-bound", 0}, {"one-byte-past", 1}} {
		t.Run(tc.name, func(t *testing.T) {
			state, primary := frameState(t)
			stdin := handPayload("PreToolUse", "content", heavy+strings.Repeat("a", limit-base+tc.over))
			if got := wireSize(t, "PreToolUse", stdin); got != limit+tc.over {
				t.Fatalf("fixture: request %d bytes, want %d", got, limit+tc.over)
			}
			got := frameFront(t, primary, fmt.Sprintf(`,"max_frame_bytes":%d`, limit), limit, frameVerdict())
			out, stderr, rc := runFramedHook(t, primary, stdin)
			call := <-got
			if tc.over == 0 {
				want, _ := json.Marshal(json.RawMessage(stdin))
				if call.err != nil || call.req == nil || call.size != limit || !bytes.Equal(call.req["payload"], want) {
					t.Fatalf("a request of exactly the bound goes out whole: err=%v sent=%t size=%d (client rc=%d stderr=%q)",
						call.err, call.req != nil, call.size, rc, stderr)
				}
				if rc != 2 || stderr != "fixture verdict ran\n" {
					t.Fatalf("the verdict did not reach the caller: rc=%d stdout=%q stderr=%q", rc, out, stderr)
				}
				return
			}
			if call.err != nil || call.req != nil {
				t.Fatalf("a request one byte past the bound must send nothing: fixture err=%v, request sent=%t (rc=%d stderr=%q)",
					call.err, call.req != nil, rc, stderr)
			}
			if rc != 2 || out != "" || !strings.HasPrefix(stderr, fmt.Sprintf("[fleetc] BLOCKED: this PreToolUse call's request %d bytes", limit+1)) {
				t.Fatalf("refused, never passed: rc=%d stdout=%q stderr=%q", rc, out, stderr)
			}
			onePayloadTooLarge(t, state, "PreToolUse")
		})
	}
}
