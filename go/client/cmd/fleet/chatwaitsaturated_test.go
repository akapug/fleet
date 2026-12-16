package main

import (
	"encoding/hex"
	"encoding/json"
	"fmt"
	"strings"
	"sync"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func ringAnswer(ring, line string) proto.Response {
	data, _ := json.Marshal(map[string]any{"ring": ring, "line": line, "token": "t-" + ring})
	return proto.Response{OK: true, Data: data}
}

func opsOf(seen []map[string]any, op string) []map[string]any {
	var out []map[string]any
	for _, r := range seen {
		if r["op"] == op {
			out = append(out, r["fields"].(map[string]any))
		}
	}
	return out
}

// THE DEAF-SEAT TOOTH (12-02, a vendor seat): a saturated front refuses the wait AND the ack work_saturated several times,
// then serves them. The waiter stays up through every refusal, delivers its row, and its ack is recorded in the same
// process: no "fleetd has not recorded it". Before the cure the ack was asked once, the ring stayed unrecorded, and every
// later wait of the seat rang the same rows.
func TestAWaiterRidesOutASaturatedFrontAndItsAckLands(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	t.Setenv("XDG_CACHE_HOME", t.TempDir())
	var waits, rungs atomic.Int32
	saturated := proto.Response{OK: false, Error: "work_saturated", Detail: "busy: fast lane queue: nothing ran"}
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		switch op {
		case "chat.wait":
			if waits.Add(1) <= 3 {
				return saturated
			}
			return ringAnswer("ring-1", "[fleet chat #room-a -> seat-a] the row")
		case "chat.rung":
			if rungs.Add(1) <= 3 {
				return saturated
			}
			return proto.Response{OK: true, Data: json.RawMessage("{}")}
		}
		return proto.Response{OK: true, Data: json.RawMessage("{}")}
	})
	out, errOut, rc := runCLI(t, "", "chat", "wait", "--sock", sock, "--key-file", keyPath, "--timeout", "30")
	if rc != 0 || !strings.Contains(out, "the row") {
		t.Fatalf("rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if n := len(opsOf(seen(), "chat.wait")); n != 4 {
		t.Fatalf("chat.wait asked %d times, want 4 (three refusals, then the ring)", n)
	}
	if n := len(opsOf(seen(), "chat.rung")); n != 4 {
		t.Fatalf("chat.rung asked %d times, want 4: a saturated ack is asked again, never given up on", n)
	}
	if strings.Contains(errOut, "not recorded") {
		t.Fatalf("the ack landed, yet the waiter says it did not: %q", errOut)
	}
}

// A ring whose ack never landed is not offered to the seat again as if new: the next wait of the key, offered it again,
// records it without printing it and parks on NEWER rows (12-02: a seat's wait returned at once ~15 times in 30 min with "+157 waiting"). The
// fake front re-offers ring-1 until it is recorded, as the doorbell does.
func TestTheNextWaitRecordsAnUnackedPrintedRingAndWakesOnlyOnNewerRows(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	t.Setenv("XDG_CACHE_HOME", t.TempDir())
	var mu sync.Mutex
	recorded, ackRefused := false, true
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		mu.Lock()
		defer mu.Unlock()
		switch op {
		case "chat.wait":
			if !recorded {
				return ringAnswer("ring-1", "[fleet chat] OLD row")
			}
			return ringAnswer("ring-2", "[fleet chat] NEW row")
		case "chat.rung":
			if ackRefused {
				return proto.Response{OK: false, Error: "internal_error", Detail: "the doorbell would not save"}
			}
			if fields["ring"] == "ring-1" {
				recorded = true
			}
			return proto.Response{OK: true, Data: json.RawMessage("{}")}
		}
		return proto.Response{OK: true, Data: json.RawMessage("{}")}
	})
	out, errOut, rc := runCLI(t, "", "chat", "wait", "--sock", sock, "--key-file", keyPath, "--timeout", "30")
	if rc != 0 || !strings.Contains(out, "OLD row") || !strings.Contains(errOut, "not recorded") {
		t.Fatalf("first wait: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	mu.Lock()
	ackRefused = false
	mu.Unlock()
	before := len(seen())
	out, errOut, rc = runCLI(t, "", "chat", "wait", "--sock", sock, "--key-file", keyPath, "--timeout", "30")
	if rc != 0 || strings.Contains(out, "OLD row") || !strings.Contains(out, "NEW row") {
		t.Fatalf("second wait printed the ring it already delivered: rc=%d stdout=%q stderr=%q", rc, out, errOut)
	}
	if ops := chatOps(seen()[before:]); strings.Join(ops, ",") != "chat.wait,chat.rung,chat.wait,chat.rung" {
		t.Fatalf("second wait's requests = %v, want the re-offered ring recorded, then the newer one", ops)
	}
}

// THE LOST-ROW TOOTH (codex 12-02): two identical posts by one caller are two rows unless the caller names one operation.
// A RETRY of an unconfirmed post keeps its row id (chatintent.go; TestARerunOfAPostThatSaidNotStoredStoresItOnce), and a
// deliberate identical post AFTER a confirmed store is a new row: the front's commit answer confirms it and ends the
// intent. The fake answers as both live fronts do (fleetd/chatread/ops.py prepare_op and post_op; fleetd-bin chat_post.rs):
// a prepare names the row to sign, never row:null for a fresh post, and a stored commit names its room and wrote:true. Its
// earlier row:null prepare is a shape no front sends for a fresh post; the client ended there before any commit, so no
// store was ever confirmed and the second post rightly read as a retry (12-02, inherited red on main).
func TestTwoIdenticalPostsWithoutAKeyAreTwoRowsAndANamedKeyIsCarried(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	t.Setenv("FLEET_CHAT_ROOM", "room-a")
	t.Setenv("XDG_RUNTIME_DIR", t.TempDir()) // the intents this test keeps stay out of the caller's own runtime dir
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		var data map[string]any
		switch op {
		case "chat.post_prepare":
			id, _ := fields["id"].(string)
			if key, _ := fields["key"].(string); key != "" {
				id = "keyed-" + key // a keyed prepare's id comes from its key (post.prepare_keyed)
			}
			data = map[string]any{"row": map[string]any{"id": id, "from": "seat-a", "text": "the same words"}, "room": "room-a",
				"typed": false, "to": nil, "sign_hex": hex.EncodeToString([]byte("arc-chat-row/1\n{}")), "notes": []string{},
				"rc": 0, "before": []any{}}
		case "chat.post":
			row, _ := fields["row"].(map[string]any)
			data = map[string]any{"lines": []string{fmt.Sprintf("posted %v to room-a", row["id"])}, "notes": []string{},
				"rc": 0, "room": "room-a", "wrote": true, "block": nil}
		default:
			data = map[string]any{}
		}
		raw, _ := json.Marshal(data)
		return proto.Response{OK: true, Data: raw}
	})
	for i := 0; i < 2; i++ {
		if _, errOut, rc := runCLI(t, "", "chat", "post", "--sock", sock, "--key-file", keyPath, "the same words"); rc != 0 {
			t.Fatalf("post %d: rc=%d stderr=%q", i, rc, errOut)
		}
	}
	if _, errOut, rc := runCLI(t, "", "chat", "post", "--sock", sock, "--key-file", keyPath, "--idempotency-key", "op-1", "the same words"); rc != 0 {
		t.Fatalf("keyed post: rc=%d stderr=%q", rc, errOut)
	}
	prepared := opsOf(seen(), "chat.post_prepare")
	if len(prepared) != 3 {
		t.Fatalf("prepares = %d", len(prepared))
	}
	if committed := opsOf(seen(), "chat.post"); len(committed) != 3 {
		t.Fatalf("commits = %d, want each post committed", len(committed))
	}
	for i, p := range prepared[:2] {
		if k, keyed := p["key"]; keyed {
			t.Fatalf("post %d carried key %v without --idempotency-key: an intentional repeat would collapse into one row", i, k)
		}
	}
	if prepared[0]["id"] == prepared[1]["id"] {
		t.Fatalf("both posts minted row id %v", prepared[0]["id"])
	}
	if prepared[2]["key"] != "op-1" {
		t.Fatalf("keyed post carried key %v, want op-1", prepared[2]["key"])
	}
}
