//go:build !linux

package main

import "testing"

func TestChatFilteredOtherReturnsEmpty(t *testing.T) {
	if got := chatFiltered(); got != "" {
		t.Fatalf("chatFiltered() = %q, want empty string on non-Linux", got)
	}
}
