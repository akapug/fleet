package main

// `fleet chat wait --down --seat S --waiter PID:START` keys the stop to one waiter, the one a census record
// judged. The client refuses the flag without --down, and a text that is not a process id and its start time,
// before any call is made; with it, the request names the waiter as chat.wait_down's `waiter`, and fleetd compares
// it under the lock a wait registers under and retires only the parked wait of that exact incarnation. The
// seat-wide `--down` alone stays what a hand asks.

import (
	"strings"
	"testing"
)

func TestAWaiterNamesItsProcessAndItsStartTime(t *testing.T) {
	for text, want := range map[string][2]int{"5757:4321": {5757, 4321}, "1:0": {1, 0}} {
		got, ok := chatWaiterField(text)
		if !ok || got["pid"] != want[0] || got["start"] != want[1] {
			t.Fatalf("%s: want pid %d start %d, got %v (%v)", text, want[0], want[1], got, ok)
		}
	}
	for _, text := range []string{"", "5757", "5757:", ":4321", "5757:4321:9", "0:4321", "-1:4321", "5757:-1", "x:4321",
		"5757:x", " 5757:4321", "5757:4321 "} {
		if got, ok := chatWaiterField(text); ok {
			t.Fatalf("%q is not a waiter a record names, and was read as %v", text, got)
		}
	}
}

func TestTheWaiterFlagIsRefusedWithoutDownAndWhenItIsNoWaiter(t *testing.T) {
	if got := chatWaitRefusal(map[string]bool{"waiter": true}, "", "5757:4321"); !strings.Contains(got, "--waiter requires --down") {
		t.Fatalf("--waiter without --down arms nothing and retires nothing: it must be refused by name, got %q", got)
	}
	keyed := map[string]bool{"down": true, "waiter": true}
	if got := chatWaitRefusal(keyed, "", "5757:4321"); got != "" {
		t.Fatalf("a keyed stop is a live spelling: %q", got)
	}
	for _, text := range []string{"", "5757", "5757:soon", "pid:start"} {
		if got := chatWaitRefusal(keyed, "", text); !strings.Contains(got, "--waiter is PID:START") {
			t.Fatalf("--waiter %q names no exact incarnation and must be refused by name, got %q", text, got)
		}
	}
	// The seat's own stop is unchanged, and --down still refuses what it always refused, the keyed form included.
	if got := chatWaitRefusal(map[string]bool{"down": true}, "", ""); got != "" {
		t.Fatalf("the seat's own --down was refused: %q", got)
	}
	for _, clash := range []string{"follow", "once", "ambient", "timeout", "replace"} {
		if got := chatWaitRefusal(map[string]bool{"down": true, "waiter": true, clash: true}, "", "5757:4321"); !strings.Contains(got, "--"+clash) {
			t.Fatalf("--down --waiter with --%s was not refused: %q", clash, got)
		}
	}
}

func TestALiveWaiterSpellingIsNoFold(t *testing.T) {
	for _, args := range [][]string{{"--down"}, {"--down", "--waiter", "5757:4321"}, {"--down", "--waiter=5757:4321"}, {"--idle", "fleet-demopc"}} {
		if got := chatWaitFoldText(args); got != "" {
			t.Fatalf("%v: a live spelling was folded: %q", args, got)
		}
	}
}

func TestIdleWaitRefusesBeaconFlags(t *testing.T) {
	if got := chatWaitRefusal(map[string]bool{"idle": true}, "", ""); got != "" {
		t.Fatalf("--idle alone must be allowed, got %q", got)
	}
	if got := chatWaitRefusal(map[string]bool{"idle": true, "timeout": true}, "", ""); got != "" {
		t.Fatalf("--idle with --timeout must be allowed, got %q", got)
	}
	for _, clash := range []string{"follow", "once", "ambient", "replace", "down", "waiter", "caught-up", "bundle", "room"} {
		if got := chatWaitRefusal(map[string]bool{"idle": true, clash: true}, "", ""); !strings.Contains(got, "--"+clash) {
			t.Fatalf("--idle with --%s must be refused, got %q", clash, got)
		}
	}
}
