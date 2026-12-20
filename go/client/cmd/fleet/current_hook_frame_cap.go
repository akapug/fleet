package main


import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"fmt"
	"math"
	"os"
	"path/filepath"
	"strings"
	"unicode/utf8"

	"github.com/akapug/fleet/client/internal/hookcount"
	"github.com/akapug/fleet/client/internal/proto"
	"github.com/akapug/fleet/client/internal/sock"
)

// outputOnlyEvent is an event whose tool already ran: PostToolUse in every harness's spelling.
func outputOnlyEvent(event string) bool {
	if canonical, ok := cursorEvents[event]; ok {
		event = canonical
	}
	if at := strings.LastIndexByte(event, ':'); at >= 0 {
		event = event[at+1:]
	}
	return event == "PostToolUse" || event == "PostToolUseFailure"
}

// hookFrameOver says why req cannot go to peer: its body, as Call would write it, passes the peer's bound. "" when
// it fits, or when a smaller payload fails to encode (Call reports that as it always did). A payload already past
// the bound whose JSON does not encode still refuses rather than falling into transport_failed and running unchecked.
func hookFrameOver(req proto.Request, peer *sock.Client) string {
	limit := peer.MaxFrameBytes()
	body, err := peer.RequestFrame(req)
	if err == nil {
		if len(body) > limit {
			return fmt.Sprintf("request %d bytes, the front reads %d (fleetd.max_frame_bytes); nothing sent", len(body), limit)
		}
		return ""
	}
	if len(req.Payload) > limit {
		return fmt.Sprintf("payload %d bytes (unreadable JSON), the front reads %d (fleetd.max_frame_bytes); nothing sent", len(req.Payload), limit)
	}
	return ""
}

func hookPayloadOverProtocol(event string, payload []byte) string {
	if outputOnlyEvent(event) || len(payload) <= proto.MaxFrameBytes-512 {
		return ""
	}
	req := proto.Request{
		Op:      "hook",
		Event:   event,
		Payload: payload,
		Fields:  map[string]any{"attempt": strings.Repeat("0", 32)},
	}
	body, err := json.Marshal(req)
	if err == nil {
		if len(body) > proto.MaxFrameBytes {
			return fmt.Sprintf("request %d bytes, the protocol reads %d (MaxFrameBytes); nothing sent", len(body), proto.MaxFrameBytes)
		}
		return ""
	}
	if len(payload) > proto.MaxFrameBytes {
		return fmt.Sprintf("payload %d bytes (unreadable JSON), the protocol reads %d (MaxFrameBytes); nothing sent", len(payload), proto.MaxFrameBytes)
	}
	return ""
}

// defaultToolResponseHead is hooks.tool_response_head_bytes when the seat sets none. The capped field is this many
// bytes of the original tool_response, its total size and its sha256, which fits fleetd.max_frame_bytes, so a Read
// of tens of megabytes is answered instead of counted payload_too_large.
const defaultToolResponseHead = 4096

// capHookPayload replaces a tool_response longer than the head setting with that head, the original byte count and
// the sha256 of the original field. The result is not the body: a rule that needs the whole output still has its
// size and its hash, and the head. A payload that is not an object, or whose tool_response already fits, is unchanged.
// Anything but tool_response (a PreToolUse's tool_input, a prompt) is left whole, so an input too large to check is
// still refused rather than cut and passed.
func capHookPayload(sockPath string, payload []byte) []byte {
	var doc map[string]json.RawMessage
	if json.Unmarshal(payload, &doc) != nil {
		return payload
	}
	raw, ok := doc["tool_response"]
	if !ok {
		return payload
	}
	headN := toolResponseHead(sockPath)
	if len(raw) <= headN {
		return payload
	}
	sum := sha256.Sum256(raw)
	head := raw
	if headN < len(head) {
		head = head[:headN]
	}
	for len(head) > 0 && !utf8.Valid(head) {
		head = head[:len(head)-1]
	}
	capped, err := json.Marshal(struct {
		Head   string `json:"head"`
		Bytes  int    `json:"bytes"`
		SHA256 string `json:"sha256"`
	}{string(head), len(raw), hex.EncodeToString(sum[:])})
	if err != nil {
		return payload
	}
	doc["tool_response"] = capped
	out, err := json.Marshal(doc)
	if err != nil {
		return payload
	}
	return out
}

// toolResponseHead is hooks.tool_response_head_bytes from the seat's settings, else defaultToolResponseHead.
// A value above 1 MiB is ignored: the cap must itself fit the front's frame.
func toolResponseHead(sockPath string) int {
	root := sock.StateRoot(sockPath)
	if n, ok := hookSettingInt(root, "hooks.tool_response_head_bytes"); ok && n >= 0 && n <= 1<<20 {
		return n
	}
	return defaultToolResponseHead
}

func hookSettingInt(root, key string) (int, bool) {
	for _, doc := range []map[string]json.RawMessage{readHookOverrides(root), readHookFlat(root)} {
		raw, ok := doc[key]
		if !ok {
			continue
		}
		var v any
		if json.Unmarshal(raw, &v) != nil {
			continue
		}
		f, ok := v.(float64)
		if ok && f == math.Trunc(f) && f >= 0 && f <= 1<<53 {
			return int(f), true
		}
	}
	return 0, false
}

func readHookOverrides(root string) map[string]json.RawMessage {
	raw, err := os.ReadFile(filepath.Join(root, "settings-overrides.json"))
	if err != nil {
		return nil
	}
	var doc struct {
		Values map[string]json.RawMessage `json:"values"`
	}
	if json.Unmarshal(raw, &doc) != nil {
		return nil
	}
	return doc.Values
}

func readHookFlat(root string) map[string]json.RawMessage {
	raw, err := os.ReadFile(filepath.Join(root, "settings.json"))
	if err != nil {
		return nil
	}
	var doc map[string]json.RawMessage
	if json.Unmarshal(raw, &doc) != nil {
		return nil
	}
	return doc
}

// refuseOversizeHook counts and refuses a decision-bearing hook whose request passes the front's bound; it exits.
func refuseOversizeHook(path, event, detail string) {
	hookcount.AppendDetail(path, event, "payload_too_large", detail)
	refuse(event, fmt.Sprintf("[fleetc] BLOCKED: this %s call's %s, so fleet's checks could not read it and the call is "+
		"refused rather than let through unchecked. Make the input smaller (split the write or the prompt).\n", event, detail))
}
