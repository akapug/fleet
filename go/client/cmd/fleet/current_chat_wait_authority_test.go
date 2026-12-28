package main

import (
	"strings"
	"sync/atomic"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestCurrentChatWaitAuthorityUnconfirmedAsksAgainAndDelivers(t *testing.T) {
	t.Setenv("FLEET_CHAT_NAME", "seat-a")
	t.Setenv("FLEET_NATIVE_SOCK", "")
	t.Setenv("XDG_CACHE_HOME", t.TempDir())
	var waits atomic.Int32
	keyPath, sock, seen := chatFakeFleetd(t, func(op string, fields map[string]any) proto.Response {
		if op == "chat.wait" && waits.Add(1) <= 2 {
			return proto.Response{
				OK:     false,
				Error:  "authority_unconfirmed",
				Detail: "this front's identity snapshot stopped being confirmed while the wait was parked; nothing was delivered, so ask again",
			}
		}
		if op == "chat.wait" {
			return ringAnswer("ring-1", "[fleet chat #room-a -> seat-a] after the snapshot came back")
		}
		return proto.Response{OK: true, Data: []byte("{}")}
	})
	out, errOut, rc := runCLI(t, "", "chat", "wait", "--sock", sock, "--key-file", keyPath, "--timeout", "30")
	if rc != 0 || !strings.Contains(out, "after the snapshot came back") {
		t.Fatalf("rc=%d stdout=%q stderr=%q: an authority_unconfirmed hold ended the beacon", rc, out, errOut)
	}
	if n := len(opsOf(seen(), "chat.wait")); n != 3 {
		t.Fatalf("chat.wait asked %d times, want 3 (two ended holds, then the ring)", n)
	}
}

// Every native identity refusal code has a client RefusalMeaning so it never prints "the service sent no reason with this code".
func TestCurrentEveryNativeAuthRefusalHasRefusalMeaning(t *testing.T) {
	for _, code := range []string{
		"authority_unconfirmed",
		"identity_snapshot_stale",
		"identity_snapshot_unconfirmed",
	} {
		if _, ok := proto.RefusalMeaning[code]; !ok {
			t.Errorf("proto.RefusalMeaning missing %q", code)
		}
		text := proto.Response{Error: code}.Text()
		if strings.Contains(text, "the service sent no reason with this code") {
			t.Errorf("proto.Response{Error:%q}.Text() = %q", code, text)
		}
	}
}
