package main

import (
	"encoding/json"
	"os"
	"os/exec"
	"path/filepath"
	"reflect"
	"strings"
	"testing"
	"time"
)

func TestPatchMetadataFlagIsExplicitAndPreservesOriginalJSON(t *testing.T) {
	path := filepath.Join(t.TempDir(), "patch.json")
	// Preserve duplicate keys for the resident to reject, not last-value-wins
	// decoding into a map in the CLI. No implicit local schema/recipe owner.
	raw := []byte(`{"binding":"lane-patch","binding":"other"}`)
	if err := os.WriteFile(path, raw, 0o600); err != nil {
		t.Fatal(err)
	}
	args := []string{"agree", "room", "tip", "--patch-metadata", path, "--bar", "red"}
	kept, patch, err := chatMeldPatch(args)
	if err != nil || string(patch) != string(raw) || !reflect.DeepEqual(kept, []string{"agree", "room", "tip", "--bar", "red"}) {
		t.Fatalf("explicit patch: args=%v patch=%s error=%v", kept, patch, err)
	}
	_, absent, err := chatMeldPatch([]string{"agree", "room", "tip"})
	if err != nil || absent != nil {
		t.Fatalf("ordinary agreement acquired patch consent: %s %v", absent, err)
	}
	literal := []string{"say", "room", "--", "--patch-metadata", path}
	kept, absent, err = chatMeldPatch(literal)
	if err != nil || absent != nil || !reflect.DeepEqual(kept, literal) {
		t.Fatalf("body flag interpreted as consent: %v %s %v", kept, absent, err)
	}
	for _, args := range [][]string{{"--patch-metadata"}, {"--patch-metadata", path, "--patch-metadata", path}, {"--patch-metadata", path + ".missing"}} {
		if _, _, err := chatMeldPatch(args); err == nil {
			t.Fatalf("accepted malformed flag: %v", args)
		}
	}
	for _, raw := range []string{"[]", "null", `{"binding":`, `{} {}`} {
		if err := os.WriteFile(path, []byte(raw), 0o600); err != nil {
			t.Fatal(err)
		}
		if _, _, err := chatMeldPatch([]string{"--patch-metadata", path}); err == nil {
			t.Fatalf("accepted non-object or invalid JSON %q", raw)
		}
	}
}

func TestPatchBlockNeverUpgradesDefaultConsent(t *testing.T) {
	// A reply cannot add agreement_v/patch to chatBlock: those are local flag
	// data only, even if a server includes similarly named unknown fields.
	var block chatBlock
	if err := json.Unmarshal([]byte(`{"room":"room","tip":"tip","key":"row","block":"AGREED","agreement_v":2,"patch":{"binding":"lane-patch"}}`), &block); err != nil {
		t.Fatal(err)
	}
	v1, err := chatBlockFields(&block, "tree", "p", "r")
	if err != nil {
		t.Fatal(err)
	}
	if _, ok := v1["agreement_v"]; ok {
		t.Fatal("server reply upgraded ordinary consent")
	}
	if _, ok := v1["patch"]; ok {
		t.Fatal("server reply supplied patch consent")
	}
	patch := json.RawMessage(`{"binding":"lane-patch"}`)
	v2, err := chatBlockFields(&block, "tree", "p", "r", patch)
	if err != nil || v2["agreement_v"] != 2 || string(v2["patch"].(json.RawMessage)) != string(patch) {
		t.Fatalf("explicit consent lost: %v %v", v2, err)
	}
	if v2["tree"] != "tree" || v2["project"] != "p" || v2["repo"] != "r" || v2["key"] == v1["key"] {
		t.Fatalf("scope or idempotency identity lost: %v", v2)
	}
	again, _ := chatBlockFields(&block, "tree", "p", "r", patch)
	changed, _ := chatBlockFields(&block, "tree", "p", "r", json.RawMessage(`{"binding":"changed"}`))
	if again["key"] != v2["key"] || changed["key"] == v2["key"] {
		t.Fatal("same row/patch must replay, a changed patch cannot reuse consent")
	}
	for _, scope := range [][2]string{{"", ""}, {"p", ""}, {"", "r"}} {
		if _, err := chatBlockFields(&block, "tree", scope[0], scope[1], patch); err == nil {
			t.Fatalf("accepted implicit scope: %v", scope)
		}
	}
	if chatForwardBlock(chatTransport{}, nil, patch) {
		t.Fatal("explicit patch consent without an outcome block succeeded")
	}
	if !chatForwardBlock(chatTransport{}, nil) {
		t.Fatal("ordinary row without block changed behavior")
	}
}

func TestPatchMetadataOnlyOnExplicitAgreementCommands(t *testing.T) {
	path := filepath.Join(t.TempDir(), "patch.json")
	if err := os.WriteFile(path, []byte(`{"binding":"lane-patch"}`), 0o600); err != nil {
		t.Fatal(err)
	}
	out, stderr, rc := runCLI(t, "", "chat", "meld", "recv", "room", "--patch-metadata", path)
	if rc != 2 || out != "" || !strings.Contains(stderr, "explicit /2 consent") {
		t.Fatalf("non-agreement acquired consent: rc=%d out=%q stderr=%q", rc, out, stderr)
	}
}

func TestChatMeldNoText(t *testing.T) {
	cases := []struct {
		args []string
		want bool
	}{
		{[]string{"say", "room", "hello"}, false},
		{[]string{"say", "room"}, true},
		{[]string{"say", "room", "--marker", "YIELD"}, true},
		{[]string{"say", "room", "--marker", "YIELD", "hello"}, false},
		{[]string{"say", "--room", "room", "hello"}, false},
		{[]string{"say", "--room", "room", "hello", "--marker", "YIELD"}, false},
		{[]string{"say", "--room", "room", "--marker", "YIELD", "hello"}, false},
		{[]string{"say", "--room", "room"}, true},
		{[]string{"say", "--room", "room", "--marker", "YIELD"}, true},
		{[]string{"say", "room", "--hold-why", "design-fork"}, true},
		{[]string{"say", "room", "--hold-class", "large"}, true},
		{[]string{"say", "--room", "room", "--hold-why", "owner", "--marker", "YIELD"}, true},
		{[]string{"say", "room", "--hold-why", "design-fork", "hello"}, false},
		{[]string{"say", "room", "--hold-class", "large", "--marker", "YIELD", "hello"}, false},
		{[]string{"say", "room", "--class", "follow-up", "--hold-why", "in-progress", "--marker", "HOLD"}, true},
		{[]string{"say", "room", "--class", "follow-up", "--marker", "HOLD", "hello"}, false},
		{[]string{"say", "room", "--until", "9", "--marker", "HOLD"}, true},
		{[]string{"say", "room", "--again", "--marker", "HOLD"}, true},
	}
	for _, tc := range cases {
		got := chatMeldNoText(tc.args)
		if got != tc.want {
			t.Errorf("chatMeldNoText(%v) = %v; want %v", tc.args, got, tc.want)
		}
	}
}

func TestChatMeldSayWithRoomFlagDoesNotHangOnPipeStdin(t *testing.T) {
	r, w, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer r.Close()
	defer w.Close()

	argv := append([]string{"-test.run=TestHelperProcess", "--"},
		"chat", "meld", "say", "--room", "meld-0-standing-scratch-pair", "a message", "--marker", "YIELD",
		"--sock", "/nonexistent/fleetd.sock", "--key-file", "/nonexistent/key")
	cmd := exec.Command(os.Args[0], argv...)
	cmd.Env = append(os.Environ(), "FLEETC_HELPER=1")
	cmd.Stdin = r

	done := make(chan error, 1)
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	go func() {
		done <- cmd.Wait()
	}()

	select {
	case <-done:
		// Exited quickly without reading open stdin pipe.
	case <-time.After(3 * time.Second):
		cmd.Process.Kill()
		t.Fatal("hang shape reproduced: fleet chat meld say --room <room> <text> --marker YIELD hung reading open stdin pipe")
	}
}
