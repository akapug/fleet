package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestExplicitBindingAndReadOnlyGrammar(t *testing.T) {
	for _, args := range [][]string{
		{}, {"list"}, {"--socket", "relative", "--key", "/missing", "list"},
		{"--socket", "/missing", "--key", "/missing", "get"},
		{"--socket", "/missing", "--key", "/missing", "list", "alpha"},
		{"--socket", "/missing", "--key", "/missing", "publish"},
		{"--socket", "/missing", "--key", "/missing", "--timeout", "0", "list"},
	} {
		var out, err bytes.Buffer
		if code := run(args, &out, &err); code != 2 || out.Len() != 0 {
			t.Fatalf("args %v code=%d stdout=%q stderr=%q", args, code, out.String(), err.String())
		}
	}
}

func TestMissingIdentityIsUnknownNotEmpty(t *testing.T) {
	var out, err bytes.Buffer
	code := run([]string{"--socket", "/missing", "--key", "/missing", "list"}, &out, &err)
	if code != 1 || out.Len() != 0 || !strings.Contains(err.String(), "UNKNOWN") {
		t.Fatalf("code=%d stdout=%q stderr=%q", code, out.String(), err.String())
	}
}
