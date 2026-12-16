package main

import (
	"os"
	"testing"
)

// A `fleet secrets` value op takes its value on stdin and never in argv, so the client must read the
// pipe for every op whose usage says "from stdin" (fleetd/toolsecrets.py USAGE). `put` names a new
// reference and `rotate` replaces an existing one's value: both read stdin.
func TestSecretsValueOpsReadStdin(t *testing.T) {
	for _, words := range [][]string{
		{"secrets", "put", "API_TOKEN"},
		{"secrets", "rotate", "API_TOKEN"},
	} {
		if !readsStdin(words) {
			t.Errorf("%v must read its value from stdin", words)
		}
	}
}

// The ops whose value is never on stdin must not block on a terminal: `remove`, `list`, `log`, `id`,
// `bind` and `unbind`, and a bare or help spelling.
func TestSecretsNonValueOpsDoNotReadStdin(t *testing.T) {
	for _, words := range [][]string{
		{"secrets", "remove", "API_TOKEN"},
		{"secrets", "list"},
		{"secrets", "log"},
		{"secrets", "id"},
		{"secrets", "bind", "API_TOKEN", "/usr/bin/env", "seat"},
		{"secrets", "unbind", "API_TOKEN", "/usr/bin/env", "seat"},
		{"secrets", "put"},
		{"secrets", "put", "--help"},
		{"secrets"},
	} {
		if readsStdin(words) {
			t.Errorf("%v must not read stdin", words)
		}
	}
}

// `secrets run` hands the bound tool its body on stdin (fleetd/toolsecrets.py USAGE), so the client reads
// the pipe for it, and never for a help spelling. The verb's answer depends on what stdin is, so the test
// stands a pipe in for it (a terminal or /dev/null is not a body).
func TestSecretsRunReadsStdin(t *testing.T) {
	read, write, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	defer read.Close()
	defer write.Close()
	saved := os.Stdin
	os.Stdin = read
	defer func() { os.Stdin = saved }()
	if !readsStdin([]string{"secrets", "run", "API_TOKEN", "--", "/usr/bin/env"}) {
		t.Error("secrets run must read the tool's body from stdin")
	}
	if readsStdin([]string{"secrets", "run", "--help"}) {
		t.Error("secrets run --help must not read stdin")
	}
}
