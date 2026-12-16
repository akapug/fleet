package proto

import (
	"bytes"
	"encoding/json"
	"errors"
	"io"
	"strings"
	"testing"
)

type shortFrameWriter struct {
	calls, shortAt int
}

func (w *shortFrameWriter) Write(p []byte) (int, error) {
	w.calls++
	if w.calls == w.shortAt {
		return len(p) - 1, nil
	}
	return len(p), nil
}

func TestFrameRejectsShortHeaderAndBodyWrites(t *testing.T) {
	for _, shortAt := range []int{1, 2} {
		w := &shortFrameWriter{shortAt: shortAt}
		if err := WriteFrame(w, HelloMsg("")); !errors.Is(err, io.ErrShortWrite) {
			t.Fatalf("short write %d returned %v", shortAt, err)
		}
		if w.calls != shortAt {
			t.Fatal("wrote more of a truncated frame")
		}
	}
}

// decode renders one marshaled message as a generic object for wire-shape
// assertions — the same view fleetd's json.loads takes.
func decode(t *testing.T, body []byte) map[string]any {
	t.Helper()
	var m map[string]any
	if err := json.Unmarshal(body, &m); err != nil {
		t.Fatalf("marshal produced invalid JSON: %v\n%s", err, body)
	}
	return m
}

func marshal(t *testing.T, v any) []byte {
	t.Helper()
	body, err := json.Marshal(v)
	if err != nil {
		t.Fatalf("marshal: %v", err)
	}
	return body
}

func TestHelloCarriesNoCredential(t *testing.T) {
	m := decode(t, marshal(t, HelloMsg("boot-1")))
	if m["op"] != "hello" || m["proto"] != float64(Version) || m["boot_id"] != "boot-1" {
		t.Fatalf("hello shape wrong: %v", m)
	}
	if _, has := m["extensions"]; has {
		t.Fatalf("a credential member in hello: %v", m)
	}
}

func TestAuthRidesTheRequest(t *testing.T) {
	m := decode(t, marshal(t, Request{Op: "session.whoami", Auth: &Auth{Key: "k", Sig: "s"}}))
	auth, ok := m["auth"].(map[string]any)
	if !ok || auth["key"] != "k" || auth["sig"] != "s" {
		t.Fatalf("auth not carried: %v", m)
	}
	if _, err := json.Marshal(Request{Op: "x", Fields: map[string]any{"auth": "forged"}}); err == nil {
		t.Fatal("a field overrode the auth member")
	}
	m = decode(t, marshal(t, Request{Op: "ping"}))
	if _, has := m["auth"]; has {
		t.Fatalf("auth member with no key: %v", m)
	}
}

func TestRequestFlatFields(t *testing.T) {
	m := decode(t, marshal(t, Request{
		Op:     "settings.get",
		Fields: map[string]any{"key": "argv.stdin_body_window_ms"},
	}))
	if m["op"] != "settings.get" {
		t.Fatalf("op wrong: %v", m)
	}
	if m["key"] != "argv.stdin_body_window_ms" {
		t.Fatalf("field not flat: %v", m)
	}
	for _, banned := range []string{"fields", "event", "payload"} {
		if _, present := m[banned]; present {
			t.Fatalf("unexpected member %q: %v", banned, m)
		}
	}
}

func TestRequestTypedFieldValues(t *testing.T) {
	m := decode(t, marshal(t, Request{
		Op: "events.tail",
		Fields: map[string]any{
			"n":     10,
			"since": 4096,
			"flag":  true,
		},
	}))
	if m["n"] != float64(10) || m["since"] != float64(4096) || m["flag"] != true {
		t.Fatalf("typed values mangled: %v", m)
	}
	m = decode(t, marshal(t, Request{
		Op:     "settings.get_many",
		Fields: map[string]any{"keys": []string{"a", "b"}},
	}))
	keys, ok := m["keys"].([]any)
	if !ok || len(keys) != 2 || keys[0] != "a" || keys[1] != "b" {
		t.Fatalf("list field mangled: %v", m)
	}
}

func TestRequestHookWireFormUnchanged(t *testing.T) {
	payload := json.RawMessage(`{"hook_event_name":"UserPromptSubmit","x":1}`)
	m := decode(t, marshal(t, Request{
		Op:      "hook",
		Event:   "UserPromptSubmit",
		Payload: payload,
	}))
	if m["op"] != "hook" || m["event"] != "UserPromptSubmit" {
		t.Fatalf("hook head wrong: %v", m)
	}
	pm, ok := m["payload"].(map[string]any)
	if !ok || pm["hook_event_name"] != "UserPromptSubmit" {
		t.Fatalf("payload not verbatim: %v", m)
	}
	if len(m) != 3 {
		t.Fatalf("hook request gained members: %v", m)
	}
}

func TestRequestFieldsCannotClaimProtocolKeys(t *testing.T) {
	for _, key := range []string{"op", "event", "payload"} {
		_, err := json.Marshal(Request{
			Op:     "settings.get",
			Fields: map[string]any{key: "sneaky"},
		})
		if err == nil || !strings.Contains(err.Error(), key) {
			t.Fatalf("Fields[%q] did not refuse: %v", key, err)
		}
	}
}

func TestRequestEmptyIsBareOp(t *testing.T) {
	m := decode(t, marshal(t, Request{Op: "settings.version"}))
	if len(m) != 1 || m["op"] != "settings.version" {
		t.Fatalf("bare op gained members: %v", m)
	}
}

// Round-trip through the real framing: what WriteFrame emits is exactly
// what ReadFrame decodes, and the domain fields arrive at top level where
// server._dispatch's {op} ∪ handler.fields check admits them.
func TestRequestFrameRoundTrip(t *testing.T) {
	var buf bytes.Buffer
	req := Request{Op: "events.append", Fields: map[string]any{
		"text": "probe", "n": 3, "nested": map[string]any{"a": []int{1, 2}},
	}}
	if err := WriteFrame(&buf, req); err != nil {
		t.Fatalf("WriteFrame: %v", err)
	}
	var got map[string]any
	if err := ReadFrame(&buf, &got); err != nil {
		t.Fatalf("ReadFrame: %v", err)
	}
	if got["op"] != "events.append" || got["text"] != "probe" {
		t.Fatalf("round trip lost fields: %v", got)
	}
	nested, ok := got["nested"].(map[string]any)
	if !ok {
		t.Fatalf("nested value mangled: %v", got)
	}
	arr, ok := nested["a"].([]any)
	if !ok || len(arr) != 2 {
		t.Fatalf("nested list mangled: %v", got)
	}
	if buf.Len() != 0 {
		t.Fatalf("frame left trailing bytes: %d", buf.Len())
	}
}

// The stub-side read: a Request decoded off the wire still exposes Op —
// fleetd-stub's dispatch depends on it.
func TestRequestUnmarshalKeepsOp(t *testing.T) {
	var buf bytes.Buffer
	if err := WriteFrame(&buf, Request{
		Op: "ping", Fields: map[string]any{"ignored": true},
	}); err != nil {
		t.Fatalf("WriteFrame: %v", err)
	}
	var req Request
	if err := ReadFrame(&buf, &req); err != nil {
		t.Fatalf("ReadFrame: %v", err)
	}
	if req.Op != "ping" {
		t.Fatalf("Op lost on unmarshal: %+v", req)
	}
}
