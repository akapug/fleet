package main

import (
	"reflect"
	"testing"
)

// `fleet dm SEAT --stdin` reads the body from stdin as `fleet chat post --stdin` does; with text before it, --stdin is a word.
func TestStdinAfterTheOperandReadsTheBodyFromStdin(t *testing.T) {
	for _, c := range []struct {
		verb  string
		args  []string
		stdin bool
		rest  []string
	}{
		{"dm", []string{"seat-b", "--stdin"}, true, []string{"seat-b"}},
		{"reply", []string{"abc123", "--stdin"}, true, []string{"abc123"}},
		{"dm", []string{"--seat", "seat-a", "seat-b", "--stdin"}, true, []string{"--seat", "seat-a", "seat-b"}},
		{"dm", []string{"seat-b", "pass", "--stdin"}, false, []string{"seat-b", "pass", "--stdin"}},
		{"post", []string{"hello", "--stdin"}, true, []string{"hello", "--stdin"}},
		{"post", []string{"note", "--dm", "bob", "--stdin"}, true, []string{"note", "--dm", "bob", "--stdin"}},
		{"post", []string{"--", "--stdin"}, false, []string{"--", "--stdin"}},
		{"dm", []string{"seat-b", "-"}, true, []string{"seat-b"}},
		{"reply", []string{"abc123", "-"}, true, []string{"abc123"}},
		{"post", []string{"-"}, true, []string{}},
		{"post", []string{"hello", "-"}, false, []string{"hello", "-"}},
		{"dm", []string{"seat-b", "--", "-"}, false, []string{"seat-b", "--", "-"}},
	} {
		got := chatStdinAfterOperand(chatScan(c.args, map[string]bool{"--seat": true}, false), c.verb)
		if got.stdin != c.stdin || !reflect.DeepEqual(got.rest, c.rest) {
			t.Fatalf("%s %v: stdin %v rest %v", c.verb, c.args, got.stdin, got.rest)
		}
	}
}
