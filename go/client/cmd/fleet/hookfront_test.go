package main

import (
	"strings"
	"testing"

	"github.com/akapug/fleet/client/internal/proto"
)

func TestHandbackReasonUsesResponseText(t *testing.T) {
	if got := handbackReason(proto.Response{Error: "hook_unavailable", Detail: "not_moved:door.store_cold"}); got != "door.store_cold" {
		t.Fatalf("not_moved reason = %q, want door.store_cold", got)
	}
	withDetail := proto.Response{Error: "op_not_native", Detail: "saturated: queue full"}
	if got := handbackReason(withDetail); got != withDetail.Text() {
		t.Fatalf("detailed handback reason = %q, want %q", got, withDetail.Text())
	}
	noDetail := proto.Response{Error: "hook_unavailable"}
	got := handbackReason(noDetail)
	want := noDetail.Text()
	if len(want) > 160 {
		want = want[:160]
	}
	if got != want || strings.HasSuffix(got, ":") {
		t.Fatalf("bare code handback reason = %q, want %q", got, want)
	}
	long := proto.Response{Error: "op_not_native", Detail: strings.Repeat("x", 200)}
	if got := handbackReason(long); len(got) != 160 {
		t.Fatalf("bounded handback len = %d, want 160", len(got))
	}
}
