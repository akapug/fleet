package main

import (
	"strings"
	"testing"
)

// TestASecondInputIsRefused: a job stages one directory; of two --input words the last won and the first was dropped
// without a word.
func TestASecondInputIsRefused(t *testing.T) {
	stderr, code := captureStderr(t, []string{"test", "--input", t.TempDir(), "--input", t.TempDir(), "--", "true"})
	if code != 1 || !strings.Contains(stderr, "a job takes one --input") {
		t.Fatalf("a second --input: code %d, stderr %q", code, stderr)
	}
}
