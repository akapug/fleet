package main

import (
	"os"
	"slices"
	"testing"
)

func TestForeignPostOwner(t *testing.T) {
	want := []string{"--foreign-service", "bridge", "--foreign-channel", "inbox",
		"--foreign-author", "remote-author", "--foreign-id", "message-42", "--foreign-owner", "  MiXeD  Case "}
	got := chatScan(append(slices.Clone(want), "--stdin"), chatPostValueFlags, false)
	if !got.stdin || !slices.Equal(got.rest, want) || !chatNoText(got.rest, "post") {
		t.Fatalf("owner must remain one metadata value: stdin=%v args=%q", got.stdin, got.rest)
	}
	body := []string{"message", "--foreign-owner", "--stdin"}
	got = chatScan(slices.Clone(body), chatPostValueFlags, false)
	if got.stdin || !slices.Equal(got.rest, body) || chatNoText(got.rest, "post") {
		t.Fatalf("literal body changed: stdin=%v args=%q", got.stdin, got.rest)
	}
}

func TestForeignPostReadsImplicitPipeBody(t *testing.T) {
	foreign := []string{"--foreign-service", "bridge", "--foreign-channel", "inbox",
		"--foreign-author", "remote-author", "--foreign-id", "message-42"}
	for _, verb := range []string{"post", "reply"} {
		t.Run(verb, func(t *testing.T) {
			args := append([]string{"--room", "room"}, foreign...)
			if verb == "reply" {
				args = append(args, "0123456789ab")
			}
			reader, writer, err := os.Pipe()
			if err != nil {
				t.Fatal(err)
			}
			defer reader.Close()
			defer writer.Close()
			const body = "literal `code` $value --foreign-author is text\n"
			if _, err := writer.WriteString(body); err != nil {
				t.Fatal(err)
			}
			if err := writer.Close(); err != nil {
				t.Fatal(err)
			}
			prior := os.Stdin
			os.Stdin = reader
			defer func() { os.Stdin = prior }()
			// An explicit body still wins: it must not consume the waiting pipe.
			inline := append(append([]string{}, args...), "inline body")
			if got, given, _ := chatBody(chatTransport{rest: inline}, verb); given || got != "" {
				t.Fatalf("inline body consumed stdin: given=%v body=%q", given, got)
			}
			// Foreign metadata is options, not a positional message; no body means read the pipe.
			got, given, _ := chatBody(chatTransport{rest: args}, verb)
			if !given || got != body {
				t.Fatalf("foreign %s lost implicit stdin: given=%v body=%q, want %q", verb, given, got, body)
			}
		})
	}
}
