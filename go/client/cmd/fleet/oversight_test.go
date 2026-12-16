package main

import (
	"os"
	"strings"
	"testing"
)

func TestOversightCommandsForwardAuthenticatedWords(t *testing.T) {
	for _, words := range [][]string{{"undo", "receipt-123"}, {"digest"}, {"toggle", "mood", "on"}, {"toggle", "mood", "off"}, {"toggle", "mood", "status"}, {"toggle", "mood"}, {"actuators"}} {
		t.Run(strings.Join(words, "_"), func(t *testing.T) {
			dir, err := os.MkdirTemp("", "oversight-")
			if err != nil {
				t.Fatal(err)
			}
			defer os.RemoveAll(dir)
			socket, request, stop := fakeCliRun(t, dir)
			defer stop()
			key := writeSeatKey(t)
			handler, ok := routeHandlers["fleet "+words[0]]
			if !ok {
				t.Fatal("missing route")
			}
			args := append(append([]string{}, words[1:]...), "--key-file", key)
			answer := handler(args, routeCall{socket: socket})
			if !answer.served || answer.exit != 0 || answer.miss != nil {
				t.Fatalf("%+v", answer)
			}
			proved, forwarded := provedKey(t, request)
			if proved != seatKeyPublic || strings.Join(forwarded, " ") != strings.Join(words, " ") {
				t.Fatalf("key=%s words=%v", proved, forwarded)
			}
		})
	}
}
