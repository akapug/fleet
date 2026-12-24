package main

import "testing"

func TestParseChatReadSeq(t *testing.T) {
	fields, _, _, _, _, errMsg := parseChatReadArgs([]string{"--room", "ops", "--seq", "2"})
	if errMsg != "" {
		t.Fatal(errMsg)
	}
	if fields["room"] != "ops" || fields["seq"] != "2" {
		t.Fatalf("fields = %v", fields)
	}
	fields, _, _, _, _, errMsg = parseChatReadArgs([]string{"--seq=4"})
	if errMsg != "" {
		t.Fatal(errMsg)
	}
	if fields["seq"] != "4" {
		t.Fatalf("fields = %v", fields)
	}
}

func TestChatNoTextSkipsPostFlags(t *testing.T) {
	for _, rest := range [][]string{
		{"--hold-why", "design-fork"},
		{"--hold-why", "owner", "--room", "ops"},
		{"--relay-owner", "rec-1"},
		{"--to-integrator"},
		{"--require-recipient"},
		{"--hold-why", "large", "--to-integrator"},
	} {
		if !chatNoText(rest, "post") {
			t.Fatalf("chatNoText(%v) = false, want true: the flags are not body text", rest)
		}
	}
	for _, rest := range [][]string{
		{"a body word"},
		{"--room", "ops", "body"},
		{"--hold-why", "design-fork", "and text"},
	} {
		if chatNoText(rest, "post") {
			t.Fatalf("chatNoText(%v) = true, want false", rest)
		}
	}
}
