package main

import (
	"os"
	"path/filepath"
	"reflect"
	"slices"
	"strings"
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

func TestBodyFileAfterTheOperandTakesTheFlag(t *testing.T) {
	for _, c := range []struct {
		verb     string
		args     []string
		bodyFile string
		rest     []string
		refuses  bool
	}{
		{"dm", []string{"seat-b", "--body-file", "/tmp/body.txt"}, "/tmp/body.txt", []string{"seat-b"}, false},
		{"reply", []string{"abc123", "--body-file", "/tmp/body.txt"}, "/tmp/body.txt", []string{"abc123"}, false},
		{"dm", []string{"--seat", "seat-a", "--body-file", "/tmp/body.txt"}, "/tmp/body.txt", []string{"--seat", "seat-a"}, false},
		// A text beside the flag: the line refuses naming both rather than choosing one and discarding the other.
		{"dm", []string{"seat-b", "pass", "--body-file", "/tmp/body.txt"}, "", nil, true},
		{"reply", []string{"abc123", "pass", "--body-file", "/tmp/body.txt"}, "", nil, true},
		// The word in the middle of a message: that message, sent as typed.
		{"dm", []string{"seat-b", "see", "--body-file", "mid", "line"}, "", []string{"seat-b", "see", "--body-file", "mid", "line"}, false},
		// `--` ends the options as chatScan left them: the token is the body's own.
		{"dm", []string{"seat-b", "--", "--body-file"}, "", []string{"seat-b", "--", "--body-file"}, false},
		// post is unchanged: chatScan took the flag at the head of the line, and a flag behind post's first word is
		// left as typed — its door (postop.rs parse) owns that line.
		{"post", []string{"--body-file", "/tmp/body.txt"}, "/tmp/body.txt", nil, false},
		{"post", []string{"hello", "--body-file", "/tmp/body.txt"}, "", []string{"hello", "--body-file", "/tmp/body.txt"}, false},
	} {
		got, err := chatBodyFileOperand(chatScan(c.args, map[string]bool{"--seat": true}, false), c.verb)
		if c.refuses != (err != nil) {
			t.Fatalf("%s %v: refused %v, want refuse %v", c.verb, c.args, err, c.refuses)
		}
		if c.refuses {
			if !strings.Contains(err.Error(), "REFUSING") {
				t.Fatalf("%s %v: %v does not name the refusal", c.verb, c.args, err)
			}
			continue
		}
		if got.bodyFile != c.bodyFile || !reflect.DeepEqual(got.rest, c.rest) {
			t.Fatalf("%s %v: bodyFile %q rest %v", c.verb, c.args, got.bodyFile, got.rest)
		}
	}
}

// The flag with no path after it refuses, naming the missing value, before anything is sent.
func TestBodyFileAfterTheOperandWithoutAValueRefuses(t *testing.T) {
	_, err := chatBodyFileOperand(chatScan([]string{"seat-b", "--body-file"}, map[string]bool{"--seat": true}, false), "dm")
	if err == nil || !strings.Contains(err.Error(), "--body-file wants a value") {
		t.Fatalf("a flag with no path must refuse naming it, got %v", err)
	}
}

// The whole call: the file's text is what the front stores, for `dm SEAT --body-file FILE` and `reply ID --body-file
// FILE`, and the words that went on the line are only the operand.
func TestBodyFileAfterTheOperandIsTheStoredBody(t *testing.T) {
	dir := t.TempDir()
	body := filepath.Join(dir, "body.txt")
	if err := os.WriteFile(body, []byte("the file's own text\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	for _, c := range []struct {
		verb string
		want []string
		args []string
	}{
		{"dm", []string{"seat-b"}, []string{"seat-b", "--body-file", body}},
		{"reply", []string{"abc123"}, []string{"abc123", "--body-file", body}},
	} {
		t.Setenv("XDG_RUNTIME_DIR", t.TempDir())
		front := &chatSendFront{}
		sock := front.serve(t)
		stdout, stderr, rc := runCLI(t, "", append([]string{"chat", c.verb, "--sock", sock, "--key-file", writeSeatKey(t)}, c.args...)...)
		if rc != 0 {
			t.Fatalf("%s %v: rc %d stdout %q stderr %q", c.verb, c.args, rc, stdout, stderr)
		}
		prepared := front.last(t)
		if verb, _ := prepared["verb"].(string); verb != c.verb {
			t.Fatalf("%s went out as verb %v, want %s", c.verb, prepared["verb"], c.verb)
		}
		if got := argWords(prepared); !slices.Equal(got, c.want) {
			t.Fatalf("%s args %v, want %v", c.verb, got, c.want)
		}
		if text, _ := prepared["body"].(string); text != "the file's own text\n" {
			t.Fatalf("%s stored body %q, want the file's own text", c.verb, text)
		}
		if strings.Contains(stdout+stderr, "NOT STORED") {
			t.Fatalf("%s %v: nothing was sent: stdout %q stderr %q", c.verb, c.args, stdout, stderr)
		}
	}
}
