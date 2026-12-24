package main

import (
	"strings"
	"testing"
)

// TestAPairThatDropsAWordIsRefused: --open-home won over --isolated-home, and --supersede-key sent no key beside
// --no-supersede or --kind LAND, each without a word.
func TestAPairThatDropsAWordIsRefused(t *testing.T) {
	for _, pair := range []struct {
		words []string
		says  string
	}{
		{[]string{"--open-home", "--isolated-home"}, "--open-home and --isolated-home"},
		{[]string{"--supersede-key", "k", "--no-supersede"}, "--supersede-key is not read"},
		{[]string{"--supersede-key", "k", "--kind", "LAND"}, "--supersede-key is not read"},
	} {
		stderr, code := captureStderr(t, append(append([]string{"test"}, pair.words...), "--", "true"))
		if code != 1 || !strings.Contains(stderr, pair.says) {
			t.Errorf("%v: code %d, stderr %q", pair.words, code, stderr)
		}
	}
}
