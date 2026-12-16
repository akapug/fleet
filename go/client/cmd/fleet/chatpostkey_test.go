package main

import (
	"os/exec"
	"reflect"
	"strings"
	"testing"
)

func TestChatPostKeyOnlyConsumesOneLeadingOperationKey(t *testing.T) {
	valued := map[string]bool{"--room": true, "--idempotency-key": true}
	for _, tc := range []struct {
		args []string
		want []string
		key  string
	}{
		{[]string{"--room", "r", "--idempotency-key", "release-canary/sha/123", "--", "literal --idempotency-key"}, []string{"--room", "r", "--", "literal --idempotency-key"}, "release-canary/sha/123"},
		{[]string{"--", "--idempotency-key", "literal"}, []string{"--", "--idempotency-key", "literal"}, ""},
		{[]string{"body", "--idempotency-key", "literal"}, []string{"body", "--idempotency-key", "literal"}, ""},
		{[]string{"--idempotency-key", "operation-1"}, nil, "operation-1"},
	} {
		got, key, err := chatPostKey(tc.args, valued)
		if err != nil || !reflect.DeepEqual(got, tc.want) || key != tc.key {
			t.Fatalf("%v: args=%v key=%q err=%v", tc.args, got, key, err)
		}
	}
	for _, args := range [][]string{{"--idempotency-key"}, {"--idempotency-key", ""}, {"--idempotency-key", "bad key"},
		{"--idempotency-key", strings.Repeat("x", 257)}, {"--idempotency-key", "one", "--idempotency-key", "two"}} {
		if _, _, err := chatPostKey(args, valued); err == nil {
			t.Fatalf("accepted malformed key %v", args)
		}
	}
}

func TestFreshNativeChatCLIProcessesCarryStableKeyAndLiteralStdin(t *testing.T) {
	client := buildClient(t)
	path, requests := attemptFront(t, []map[string]any{
		{"ok": true, "data": map[string]any{"rc": 0}},
		{"ok": true, "data": map[string]any{"rc": 0}},
	})
	keyFile := writeSeatKey(t)
	for i := 0; i < 2; i++ {
		cmd := exec.Command(client, "chat", "post", "--sock", path, "--key-file", keyFile,
			"--idempotency-key", "release-canary/sha/123", "--room", "r", "--stdin")
		cmd.Stdin = strings.NewReader("literal `$body` --idempotency-key text\n")
		if out, err := cmd.CombinedOutput(); err != nil {
			t.Fatalf("post: %v %s", err, out)
		}
		request := <-requests
		if request["op"] != "chat.post_prepare" || request["key"] != "release-canary/sha/123" ||
			request["body"] != "literal `$body` --idempotency-key text\n" {
			t.Fatalf("wire request lost stable key/body: %v", request)
		}
		if strings.Contains(strings.Join(chatKeyStrings(request["args"]), " "), "--idempotency-key") {
			t.Fatalf("operation key leaked into body grammar: %v", request)
		}
	}
}

func chatKeyStrings(value any) []string {
	var out []string
	for _, v := range value.([]any) {
		out = append(out, v.(string))
	}
	return out
}

func TestKeyedPostRefusesOlderHandlerWithoutDroppingKey(t *testing.T) {
	client := buildClient(t)
	path, requests := attemptFront(t, []map[string]any{
		{"ok": false, "error": "unsupported_field"}, {"ok": false, "error": "unsupported_field"},
	})
	cmd := exec.Command(client, "chat", "post", "--sock", path, "--key-file", writeSeatKey(t),
		"--idempotency-key", "release-canary/sha/123", "--room", "r", "--", "body")
	if out, err := cmd.CombinedOutput(); err == nil || !strings.Contains(string(out), "unsupported_field") {
		t.Fatalf("old handler did not refuse clearly: %v %s", err, out)
	}
	for i := 0; i < 2; i++ {
		if got := <-requests; got["key"] != "release-canary/sha/123" || got["op"] != "chat.post_prepare" {
			t.Fatalf("weakened keyed retry: %v", got)
		}
	}
}
